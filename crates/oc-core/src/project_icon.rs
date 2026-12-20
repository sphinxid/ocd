//! Project icon discovery (`core/src/project/icon.ts`, 2.6.4): the repository's app icon (Xcode asset catalogs, Icon
//! Composer bundles, `.icns` files, Windows icon sets, Tauri/Electron build icons, favicons, logos), found by a bounded
//! breadth-first walk, ranked, and stored as a `data:` URL in `project.icon_url`. Oversized rasters are downsampled
//! to fit.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use base64::Engine;
use once_cell::sync::Lazy;
use regex::Regex;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::Value;

use crate::bus::Bus;

/// Bumped when discovery changes, so every project is discovered again once (`refreshStale`).
pub const DISCOVERY_VERSION: i64 = 2;
const DISCOVERY_VERSION_KEY: &str = "project.icon.discovery_version";
const MAX_DATA_URL_BYTES: i64 = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SVG_BYTES: u64 = 64 * 1024;
const MAX_RASTER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_RASTER_SIDE: u32 = 4096;
const MAX_WALK_DEPTH: usize = 4;
const MAX_WALK_DIRS: usize = 400;
const MAX_WALK_ENTRIES: usize = 8000;
const MAX_DIR_ENTRIES: usize = 128;
const MAX_COMPOSER_LAYERS: usize = 32;
const COMPOSER_CANVAS: f64 = 128.0;
const COMPOSER_SOURCE_CANVAS: f64 = 1024.0;
const SVG_DATA_PREFIX: &str = "data:image/svg+xml;base64,";
const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

const IMAGES: &[&str] = &[".svg", ".png", ".ico", ".jpg", ".jpeg", ".webp"];
const RASTERS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp"];
const COMPOSER_ASSETS: &[&str] = &[".svg", ".png", ".jpg", ".jpeg"];
const ICNS_ORDER: [&str; 8] = ["ic07", "ic13", "ic08", "ic12", "ic14", "ic09", "ic11", "ic10"];

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "out",
    "build",
    "DerivedData",
    "Pods",
    "vendor",
    "third_party",
    "artifacts",
    "examples",
    "fixtures",
    "test",
    "tests",
    "coverage",
    "tmp",
    "research",
    "tools",
];

const APP_ICON_DIRS: &[&str] = &["src-tauri/icons", "resources", "icons", "extension/icons", "packaging"];

const ASSET_PARENTS: &[&str] =
    &["", "public", "static", "assets", "icons", "packaging", "resources", "art", "app", "site", "web", "website"];

static WINDOWS_ICON: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^icon-(\d+)\.png$").unwrap());
static COLOR: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(gray|extended-gray|srgb|extended-srgb|display-p3):([^:]+)$").unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    AppIconSet,
    Composer,
    Icns,
    Windows,
    File,
}

#[derive(Debug, Clone)]
struct Candidate {
    rel: String,
    kind: Kind,
    tier: u32,
    subtier: u32,
    depth: usize,
    named: bool,
}

/// Direct probes for paths the walk skips (`build/`), non-standard names, or standard iOS/macOS catalogs that a busy
/// tree shouldn't hide.
const FIXED_PROBES: [(&str, Kind, u32, u32); 7] = [
    ("Assets.xcassets/AppIcon.appiconset", Kind::AppIconSet, 0, 0),
    ("ios/App/Assets.xcassets/AppIcon.appiconset", Kind::AppIconSet, 0, 0),
    ("build/icon.icns", Kind::Icns, 0, 2),
    ("build/icon.svg", Kind::File, 0, 3),
    ("build/icon.png", Kind::File, 0, 4),
    ("src-tauri/icons/128x128@2x.png", Kind::File, 0, 4),
    ("resources/windows", Kind::Windows, 0, 5),
];

/// A discovered icon: its path relative to the project root and its `data:` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icon {
    pub path: String,
    pub url: String,
}

/// The type of a directory entry, as `readDirectoryEntries` reports it (a link is not followed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
}

/// The directory listing the scan reads (`FSUtil.readDirectoryEntries`), so a test can make one fail or crowd it.
pub trait Fs: Send + Sync {
    fn read_dir(&self, dir: &Path) -> std::io::Result<Vec<DirEntry>>;
}

/// The machine's filesystem.
pub struct RealFs;

impl Fs for RealFs {
    fn read_dir(&self, dir: &Path) -> std::io::Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = match entry.file_type() {
                Ok(t) if t.is_symlink() => EntryKind::Symlink,
                Ok(t) if t.is_dir() => EntryKind::Directory,
                Ok(t) if t.is_file() => EntryKind::File,
                _ => EntryKind::Other,
            };
            out.push(DirEntry { name: entry.file_name().to_string_lossy().into_owned(), kind });
        }
        Ok(out)
    }
}

/// Why a raster could not be resized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeError {
    /// It doesn't decode, or no size fits (`Image.DecodeError`, `Image.SizeError`).
    Rejected,
    /// The resizer is missing or failed (`Image.ResizerUnavailableError`, a defect).
    Unavailable,
}

/// `Image.normalize` as the icon scan uses it (`ProjectIcon.Resizer`): base64 content and mime in, base64 content and
/// mime out.
pub type Resizer = dyn Fn(&str, &str, &str, &oc_tools::tool::ImageLimits) -> Result<(String, String), ResizeError> + Send + Sync;

/// The default resizer: `oc_tools::image::normalize`, a panic counting as unavailable.
pub fn default_resizer(resource: &str, content: &str, mime: &str, limits: &oc_tools::tool::ImageLimits) -> Result<(String, String), ResizeError> {
    let run = std::panic::AssertUnwindSafe(|| oc_tools::image::normalize(resource, content, mime, limits));
    match std::panic::catch_unwind(run) {
        Ok(Ok(normalized)) => Ok((normalized.mime, normalized.content)),
        Ok(Err(_)) => Err(ResizeError::Rejected),
        Err(_) => Err(ResizeError::Unavailable),
    }
}

/// What a scan reads with.
#[derive(Clone, Copy)]
pub struct Scanner<'a> {
    pub fs: &'a dyn Fs,
    pub resizer: Option<&'a Resizer>,
}

impl Default for Scanner<'static> {
    fn default() -> Self {
        Scanner { fs: &RealFs, resizer: Some(&default_resizer) }
    }
}

/// A scan's result: the icon, and whether every read it needed succeeded (only a complete scan that finds nothing
/// clears a stored icon).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub image: Option<Icon>,
    pub complete: bool,
}

/// `path.extname(file).toLowerCase()`.
fn extname(file: &Path) -> String {
    file.extension().map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase())).unwrap_or_default()
}

fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn relative(root: &Path, file: &Path) -> String {
    oc_git::paths::relative(root, file)
}

fn mime_for(file: &Path) -> &'static str {
    match extname(file).as_str() {
        ".ico" => "image/x-icon",
        ".svg" => "image/svg+xml",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        ".json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64(bytes))
}

fn base64_length(len: usize) -> i64 {
    (len as i64 + 2) / 3 * 4
}

fn clamp(value: f64, min: f64, max: f64) -> f64 {
    value.max(min).min(max)
}

/// `fmtNum`: five decimals at most, written as JavaScript writes the number.
fn fmt_num(value: f64) -> String {
    if value.abs() < 1e-5 {
        return "0".into();
    }
    let rounded: f64 = format!("{value:.5}").parse().unwrap_or(value);
    if rounded == 0.0 {
        return "0".into();
    }
    format!("{rounded}")
}

fn escape_xml_attr(value: &str) -> String {
    value.replace('&', "&amp;").replace('"', "&quot;").replace('\'', "&#39;").replace('<', "&lt;").replace('>', "&gt;")
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// A `ScanState`: cleared when a read fails for any reason but a missing file.
struct State {
    complete: bool,
}

impl Scanner<'_> {
    /// `discover`: the icon under `directory`, if any.
    pub fn discover(&self, directory: &Path) -> Option<Icon> {
        self.scan(directory).image
    }

    /// `scan`.
    pub fn scan(&self, directory: &Path) -> Scan {
        let incomplete = Scan { image: None, complete: false };
        let Ok(root) = oc_util::fs::canonicalize(directory) else { return incomplete };
        let Ok(root_entries) = self.fs.read_dir(&root) else { return incomplete };
        let mut state = State { complete: true };
        let repo = root.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let candidates = self.collect(&root, root_entries, &repo, &mut state);
        for item in candidates {
            let Some(target) = resolve_contained(&root, &root.join(&item.rel), &mut state) else { continue };
            let rendered = match item.kind {
                Kind::Composer => self.load_composer(&root, &target, &mut state),
                Kind::Icns => self.load_icns(&root, &target, &mut state),
                Kind::AppIconSet | Kind::Windows => self.load_directory_icons(&root, &target, item.kind == Kind::Windows, &mut state),
                Kind::File => self
                    .load_resolved_image(&target, IMAGES, MAX_DATA_URL_BYTES, &mut state)
                    .map(|url| Icon { path: relative(&root, &target), url }),
            };
            if let Some(image) = rendered {
                return Scan { image: Some(image), complete: state.complete };
            }
        }
        Scan { image: None, complete: state.complete }
    }

    /// `collectCandidates`: the fixed probes, then a breadth-first walk bounded by the directories it opens and the
    /// entries it reads; any truncation marks the scan incomplete.
    fn collect(&self, root: &Path, root_entries: Vec<DirEntry>, repo: &str, state: &mut State) -> Vec<Candidate> {
        let mut by_rel: HashMap<String, Candidate> = HashMap::new();
        let mut add = |rel: &str, kind: Kind, tier: u32, subtier: u32| {
            let depth = rel.split('/').count();
            let next = Candidate { rel: rel.to_string(), kind, tier, subtier, depth, named: is_named(rel, repo) };
            match by_rel.get(rel) {
                Some(existing) if compare_candidate(&next, existing) != Ordering::Less => {}
                _ => {
                    by_rel.insert(rel.to_string(), next);
                }
            }
        };
        for (rel, kind, tier, subtier) in FIXED_PROBES {
            match root.join(rel).try_exists() {
                Ok(true) => add(rel, kind, tier, subtier),
                Ok(false) => {}
                Err(_) => state.complete = false,
            }
        }
        struct Dir {
            dir: PathBuf,
            rel: String,
            depth: usize,
            entries: Option<Vec<DirEntry>>,
        }
        let mut queue = std::collections::VecDeque::from([Dir { dir: root.to_path_buf(), rel: String::new(), depth: 0, entries: Some(root_entries) }]);
        let (mut dirs_visited, mut entries_visited) = (0usize, 0usize);
        while let Some(current) = queue.pop_front() {
            if dirs_visited >= MAX_WALK_DIRS || entries_visited >= MAX_WALK_ENTRIES {
                state.complete = false;
                break;
            }
            dirs_visited += 1;
            let entries = match current.entries {
                Some(entries) => entries,
                None => match self.fs.read_dir(&current.dir) {
                    Ok(entries) => entries,
                    Err(_) => {
                        state.complete = false;
                        continue;
                    }
                },
            };
            let mut sorted = entries;
            sorted.sort_by(|a, b| oc_schema::collate::locale_compare(&a.name, &b.name));
            let rel_dir = current.rel.to_lowercase();
            let parent_name = rel_dir.rsplit('/').next().unwrap_or("").to_string();
            for entry in sorted {
                if entries_visited >= MAX_WALK_ENTRIES {
                    state.complete = false;
                    break;
                }
                entries_visited += 1;
                if entry.name.starts_with('.') {
                    continue;
                }
                let rel = if current.rel.is_empty() { entry.name.clone() } else { format!("{}/{}", current.rel, entry.name) };
                let child_depth = current.depth + 1;
                let lower = entry.name.to_lowercase();
                if entry.kind == EntryKind::Directory {
                    if lower.ends_with(".appiconset") {
                        add(&rel, Kind::AppIconSet, 0, 0);
                        continue;
                    }
                    if lower.ends_with(".icon") {
                        add(&rel, Kind::Composer, 0, 1);
                        continue;
                    }
                    if child_depth < MAX_WALK_DEPTH && !SKIP_DIRS.contains(&entry.name.as_str()) {
                        queue.push_back(Dir { dir: current.dir.join(&entry.name), rel, depth: child_depth, entries: None });
                    }
                    continue;
                }
                if !matches!(entry.kind, EntryKind::File | EntryKind::Symlink) {
                    continue;
                }
                if let Some((kind, tier, subtier)) = classify_walked_file(&lower, &rel_dir, &parent_name) {
                    add(&rel, kind, tier, subtier);
                }
            }
        }
        let mut out: Vec<Candidate> = by_rel.into_values().collect();
        out.sort_by(compare_candidate);
        out
    }

    /// `loadDirectoryIcons`: an asset catalog's images (128 and 256 first, then 512 and 64), or a Windows set's
    /// `icon-<size>.png` nearest 128.
    fn load_directory_icons(&self, root: &Path, dir: &Path, windows: bool, state: &mut State) -> Option<Icon> {
        let entries = match self.fs.read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => {
                state.complete = false;
                return None;
            }
        };
        let rank = |file: &str| -> f64 {
            if windows {
                let size = WINDOWS_ICON.captures(file).and_then(|c| c[1].parse::<f64>().ok()).unwrap_or(f64::NAN);
                return (size - 128.0).abs();
            }
            if file.contains("128") || file.contains("256") {
                0.0
            } else if file.contains("512") || file.contains("64") {
                1.0
            } else {
                2.0
            }
        };
        let mut files: Vec<String> = entries
            .into_iter()
            .filter(|e| matches!(e.kind, EntryKind::File | EntryKind::Symlink))
            .map(|e| e.name)
            .filter(|name| if windows { WINDOWS_ICON.is_match(name) } else { IMAGES.contains(&extname(Path::new(name)).as_str()) })
            .collect();
        files.sort_by(|a, b| utf16_cmp(a, b));
        files.sort_by(|a, b| rank(a).partial_cmp(&rank(b)).unwrap_or(Ordering::Equal));
        for name in files.into_iter().take(MAX_DIR_ENTRIES) {
            let Some(resolved) = resolve_contained(dir, &dir.join(&name), state) else { continue };
            if let Some(url) = self.load_resolved_image(&resolved, IMAGES, MAX_DATA_URL_BYTES, state) {
                return Some(Icon { path: relative(root, &resolved), url });
            }
        }
        None
    }

    /// `loadIcns`: the PNG chunk of an `.icns` container that fits, preferring the 128 and 256 sizes.
    fn load_icns(&self, root: &Path, file: &Path, state: &mut State) -> Option<Icon> {
        let raw = read_resolved_file(file, MAX_RASTER_BYTES, state)?;
        let extracted = extract_icns_png(&raw, MAX_DATA_URL_BYTES)?;
        let url = self.fit_image_bytes(file, ".png", "image/png", &extracted, MAX_DATA_URL_BYTES, state)?;
        Some(Icon { path: relative(root, file), url })
    }

    /// `loadComposer`: an Icon Composer bundle's visible layers composited back to front over its fill, or its only
    /// layer as is.
    fn load_composer(&self, root: &Path, bundle: &Path, state: &mut State) -> Option<Icon> {
        let manifest_path = resolve_contained(bundle, &bundle.join("icon.json"), state)?;
        if extname(&manifest_path) != ".json" {
            return None;
        }
        let manifest = read_resolved_file(&manifest_path, MAX_MANIFEST_BYTES, state)?;
        let config: ComposerManifest = serde_json::from_slice(&manifest).ok()?;
        let mut raw_layers: Vec<(String, &ComposerLayer)> = Vec::new();
        for group in &config.groups {
            if is_hidden(group.hidden, group.hidden_specializations.as_deref()) {
                continue;
            }
            for layer in group.layers.iter().flatten() {
                if is_hidden(layer.hidden, layer.hidden_specializations.as_deref()) {
                    continue;
                }
                let Some(name) = pick_specialization(layer.image_name.as_ref(), layer.image_name_specializations.as_deref()) else { continue };
                if name.is_empty() || name.contains('\0') {
                    continue;
                }
                raw_layers.push((name.clone(), layer));
            }
        }
        if raw_layers.is_empty() || raw_layers.len() > MAX_COMPOSER_LAYERS {
            return None;
        }
        let root_fill = parse_composer_fill(pick_fill(config.fill.as_ref(), config.fill_specializations.as_deref()));
        struct Loaded {
            file: PathBuf,
            ext: String,
            mime: &'static str,
            bytes: Vec<u8>,
            geometry: Geometry,
        }
        let mut loaded: Vec<Loaded> = Vec::new();
        for (name, layer) in raw_layers {
            let resolved = resolve_contained(bundle, &bundle.join("Assets").join(&name), state)?;
            let ext = extname(&resolved);
            if !COMPOSER_ASSETS.contains(&ext.as_str()) {
                return None;
            }
            let bytes = read_resolved_file(&resolved, if ext == ".svg" { MAX_SVG_BYTES } else { MAX_RASTER_BYTES }, state)?;
            let mime = mime_for(&resolved);
            let position = layer.position.as_ref();
            let scale = position.and_then(|p| p.scale).filter(|s| s.is_finite()).map(|s| clamp(s, 0.01, 16.0)).unwrap_or(1.0);
            let translation = position.and_then(|p| p.translation.as_ref());
            let point = |i: usize| translation.and_then(|t| t.get(i).copied()).filter(|v| v.is_finite()).map(|v| clamp(v, -2048.0, 2048.0)).unwrap_or(0.0);
            let geometry = Geometry {
                dims: if mime == "image/png" { png_dimensions(&bytes) } else { None },
                scale,
                tx: point(0),
                ty: point(1),
                fill: parse_composer_fill(pick_fill(layer.fill.as_ref(), layer.fill_specializations.as_deref())),
            };
            loaded.push(Loaded { file: resolved, ext, mime, bytes, geometry });
        }
        let primary = relative(root, &loaded[0].file);
        let first = loaded[0].geometry.rect();
        if loaded.len() == 1 && root_fill.is_none() && loaded[0].geometry.fill.is_none() && is_default_rect(&first) {
            let only = &loaded[0];
            let url = self.fit_image_bytes(&only.file, &only.ext, only.mime, &only.bytes, MAX_DATA_URL_BYTES, state)?;
            return Some(Icon { path: primary, url });
        }
        // Reserve the outer SVG's budget before resizing rasters, so a wrapper of several layers fits.
        let max_inner_svg_bytes = ((MAX_DATA_URL_BYTES - SVG_DATA_PREFIX.len() as i64) * 3) / 4;
        let gradient_overhead = |fill: Option<&Fill>| fill.filter(|f| f.colors.len() > 1).map(|f| 80 + f.colors.len() as i64 * 64).unwrap_or(0);
        let overhead = 160
            + gradient_overhead(root_fill.as_ref())
            + loaded.iter().map(|item| 320 + gradient_overhead(item.geometry.fill.as_ref())).sum::<i64>();
        let svg_bytes: i64 = loaded
            .iter()
            .filter(|item| item.ext == ".svg")
            .map(|item| SVG_DATA_PREFIX.len() as i64 + base64_length(item.bytes.len()))
            .sum();
        let rasters = loaded.iter().filter(|item| item.ext != ".svg").count() as i64;
        let raster_budget = if rasters > 0 { (max_inner_svg_bytes - overhead - svg_bytes).div_euclid(rasters) } else { 0 };
        let mut prepared: Vec<(Geometry, String)> = Vec::new();
        for item in loaded {
            let url = if item.ext == ".svg" {
                data_url(item.mime, &item.bytes)
            } else {
                self.fit_image_bytes(&item.file, &item.ext, item.mime, &item.bytes, raster_budget, state)?
            };
            prepared.push((item.geometry, url));
        }
        let wrapped = render_composer_svg(&prepared, root_fill.as_ref());
        (wrapped.len() as i64 <= MAX_DATA_URL_BYTES).then_some(Icon { path: primary, url: wrapped })
    }

    fn load_resolved_image(&self, file: &Path, extensions: &[&str], max_url_bytes: i64, state: &mut State) -> Option<String> {
        let ext = extname(file);
        if !extensions.contains(&ext.as_str()) {
            return None;
        }
        let bytes = read_resolved_file(file, if RASTERS.contains(&ext.as_str()) { MAX_RASTER_BYTES } else { MAX_SVG_BYTES }, state)?;
        self.fit_image_bytes(file, &ext, mime_for(file), &bytes, max_url_bytes, state)
    }

    /// `fitImageBytes`: the image as a `data:` URL within `max_url_bytes`, a raster downsampled when it is larger. A
    /// resizer that is missing or fails marks the scan incomplete.
    fn fit_image_bytes(&self, file: &Path, ext: &str, mime: &str, bytes: &[u8], max_url_bytes: i64, state: &mut State) -> Option<String> {
        let direct = data_url(mime, bytes);
        if direct.len() as i64 <= max_url_bytes {
            return Some(direct);
        }
        if !RASTERS.contains(&ext) {
            return None;
        }
        let prefix = format!("data:{mime};base64,");
        match self.resize_raster(file, mime, bytes, max_url_bytes - prefix.len() as i64) {
            Err(ResizeError::Unavailable) => {
                state.complete = false;
                None
            }
            Err(ResizeError::Rejected) => None,
            Ok((mime, content)) => {
                let url = format!("data:{mime};base64,{content}");
                (url.len() as i64 <= max_url_bytes).then_some(url)
            }
        }
    }

    /// `resizeRaster`: 128, 96, 64 and 48 pixels square at most, keeping transparency (a JPEG answer for a PNG or WebP
    /// is passed over), or 128 for a JPEG.
    fn resize_raster(&self, file: &Path, mime: &str, bytes: &[u8], max_base64_bytes: i64) -> Result<(String, String), ResizeError> {
        if max_base64_bytes < 128 {
            return Err(ResizeError::Rejected);
        }
        if mime == "image/png" {
            match png_dimensions(bytes) {
                Some((w, h)) if w <= MAX_RASTER_SIDE && h <= MAX_RASTER_SIDE => {}
                _ => return Err(ResizeError::Rejected),
            }
        }
        let Some(resize) = self.resizer else { return Err(ResizeError::Unavailable) };
        let content = base64(bytes);
        let resource = format!("file://{}", file.display());
        let sides: &[u32] = if mime == "image/jpeg" { &[128] } else { &[128, 96, 64, 48] };
        for side in sides {
            let limits = oc_tools::tool::ImageLimits { auto_resize: true, max_width: *side, max_height: *side, max_base64_bytes: max_base64_bytes as u64 };
            let run = std::panic::AssertUnwindSafe(|| resize(&resource, &content, mime, &limits));
            let (out_mime, out) = match std::panic::catch_unwind(run) {
                Ok(result) => result?,
                Err(_) => return Err(ResizeError::Unavailable),
            };
            if mime != "image/jpeg" && out_mime == "image/jpeg" {
                continue;
            }
            if out.len() as i64 <= max_base64_bytes {
                return Ok((out_mime, out));
            }
        }
        Err(ResizeError::Rejected)
    }
}

/// `resolveContained`: the real path of `target` when it lies strictly inside `container`; a failure other than a
/// missing file marks the scan incomplete.
fn resolve_contained(container: &Path, target: &Path, state: &mut State) -> Option<PathBuf> {
    let resolved = match oc_util::fs::canonicalize(target) {
        Ok(resolved) => resolved,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                state.complete = false;
            }
            return None;
        }
    };
    (resolved != container && oc_git::paths::contains(container, &resolved)).then_some(resolved)
}

/// `readResolvedFile`: a regular file of 1 byte to `max_bytes`.
fn read_resolved_file(file: &Path, max_bytes: u64, state: &mut State) -> Option<Vec<u8>> {
    let info = match std::fs::metadata(file) {
        Ok(info) => info,
        Err(_) => {
            state.complete = false;
            return None;
        }
    };
    if !info.is_file() || info.len() == 0 || info.len() > max_bytes {
        return None;
    }
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(_) => {
            state.complete = false;
            return None;
        }
    };
    (!bytes.is_empty() && bytes.len() as u64 <= max_bytes).then_some(bytes)
}

fn classify_walked_file(lower: &str, rel_dir: &str, parent_name: &str) -> Option<(Kind, u32, u32)> {
    if lower.ends_with(".icns") {
        return Some((Kind::Icns, 0, 2));
    }
    match lower {
        "app-icon.svg" => return Some((Kind::File, 0, 3)),
        "app-icon.png" => return Some((Kind::File, 0, 4)),
        _ => {}
    }
    if APP_ICON_DIRS.contains(&rel_dir) {
        match lower {
            "icon.svg" => return Some((Kind::File, 0, 3)),
            "icon.png" => return Some((Kind::File, 0, 4)),
            _ => {}
        }
    }
    match lower {
        "apple-touch-icon.png" => return Some((Kind::File, 1, 0)),
        "favicon.svg" => return Some((Kind::File, 2, 0)),
        "favicon.png" => return Some((Kind::File, 3, 0)),
        "favicon.ico" => return Some((Kind::File, 3, 2)),
        _ => {}
    }
    if !ASSET_PARENTS.contains(&parent_name) {
        return None;
    }
    match lower {
        "icon.svg" => Some((Kind::File, 2, 1)),
        "icon.png" => Some((Kind::File, 3, 1)),
        "logo.svg" => Some((Kind::File, 4, 0)),
        "logo.png" => Some((Kind::File, 4, 1)),
        _ => None,
    }
}

/// App icons first; then depth beats tier among web icons (a root `favicon.svg` beats a nested
/// `site/public/apple-touch-icon.png`), while the tier still decides within a depth; then a path naming the
/// repository, the subtier and the path.
fn compare_candidate(a: &Candidate, b: &Candidate) -> Ordering {
    let group = |c: &Candidate| u32::from(c.tier != 0);
    group(a)
        .cmp(&group(b))
        .then(a.depth.cmp(&b.depth))
        .then(a.tier.cmp(&b.tier))
        .then(b.named.cmp(&a.named))
        .then(a.subtier.cmp(&b.subtier))
        .then_with(|| oc_schema::collate::locale_compare(&a.rel, &b.rel))
}

fn is_named(rel: &str, repo: &str) -> bool {
    if repo.encode_utf16().count() < 2 {
        return false;
    }
    let lower = rel.to_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    segments[segments.len().saturating_sub(3)..].iter().any(|segment| segment.contains(repo))
}

/// `extractIcnsPng`: the embedded PNG chunks (at most 4096 pixels a side) of an `.icns` container, in `ICNS_ORDER`,
/// the first that fits the data URL budget, else the first listed, else the first found. JPEG 2000 and PackBits
/// chunks are skipped.
fn extract_icns_png(bytes: &[u8], max_data_url_bytes: i64) -> Option<Vec<u8>> {
    if bytes.len() < 8 || &bytes[..4] != b"icns" {
        return None;
    }
    let declared = u32::from_be_bytes(bytes[4..8].try_into().ok()?) as usize;
    if declared < 8 {
        return None;
    }
    let end = bytes.len().min(declared);
    let mut chunks: Vec<(&[u8], &[u8])> = Vec::new();
    let mut offset = 8usize;
    while offset + 8 <= end {
        let kind = &bytes[offset..offset + 4];
        let length = u32::from_be_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        if length < 8 || offset + length > end {
            break;
        }
        let payload = &bytes[offset + 8..offset + length];
        if let Some((w, h)) = png_dimensions(payload)
            && w <= MAX_RASTER_SIDE
            && h <= MAX_RASTER_SIDE
            && !chunks.iter().any(|(k, _)| *k == kind)
        {
            chunks.push((kind, payload));
        }
        offset += length;
    }
    let first = chunks.first()?.1;
    let max_raw = ((max_data_url_bytes - "data:image/png;base64,".len() as i64) * 3) / 4;
    let ordered: Vec<&[u8]> =
        ICNS_ORDER.iter().filter_map(|tag| chunks.iter().find(|(k, _)| *k == tag.as_bytes()).map(|(_, p)| *p)).collect();
    let picked = ordered.iter().find(|p| p.len() as i64 <= max_raw).or(ordered.first()).copied().unwrap_or(first);
    Some(picked.to_vec())
}

// ---------- Icon Composer ----------

#[derive(Debug, Deserialize)]
struct Point {
    x: Option<f64>,
    y: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Orientation {
    start: Option<Point>,
    stop: Option<Point>,
}

#[derive(Debug, Deserialize)]
struct ComposerFill {
    solid: Option<String>,
    #[serde(rename = "automatic-gradient")]
    automatic_gradient: Option<String>,
    #[serde(rename = "linear-gradient")]
    linear_gradient: Option<Vec<String>>,
    orientation: Option<Orientation>,
}

/// A fill, or one of the keyword strings manifests also use ("automatic", "none", "system-light", …).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FillValue {
    Object(ComposerFill),
    Keyword(#[allow(dead_code)] String),
}

#[derive(Debug, Deserialize)]
struct Specialization<T> {
    appearance: Option<String>,
    value: Option<T>,
}

#[derive(Debug, Deserialize)]
struct Position {
    scale: Option<f64>,
    #[serde(rename = "translation-in-points")]
    translation: Option<Vec<f64>>,
}

#[derive(Debug, Deserialize)]
struct ComposerLayer {
    #[serde(rename = "image-name")]
    image_name: Option<String>,
    #[serde(rename = "image-name-specializations")]
    image_name_specializations: Option<Vec<Specialization<String>>>,
    hidden: Option<bool>,
    #[serde(rename = "hidden-specializations")]
    hidden_specializations: Option<Vec<Specialization<bool>>>,
    fill: Option<FillValue>,
    #[serde(rename = "fill-specializations")]
    fill_specializations: Option<Vec<Specialization<FillValue>>>,
    position: Option<Position>,
}

#[derive(Debug, Deserialize)]
struct ComposerGroup {
    hidden: Option<bool>,
    #[serde(rename = "hidden-specializations")]
    hidden_specializations: Option<Vec<Specialization<bool>>>,
    layers: Option<Vec<ComposerLayer>>,
}

#[derive(Debug, Deserialize)]
struct ComposerManifest {
    groups: Vec<ComposerGroup>,
    fill: Option<FillValue>,
    #[serde(rename = "fill-specializations")]
    fill_specializations: Option<Vec<Specialization<FillValue>>>,
}

fn pick_specialization<'a, T>(direct: Option<&'a T>, specs: Option<&'a [Specialization<T>]>) -> Option<&'a T> {
    if direct.is_some() {
        return direct;
    }
    let specs = specs?;
    specs
        .iter()
        .find(|s| s.appearance.is_none() && s.value.is_some())
        .or_else(|| specs.iter().find(|s| s.value.is_some()))
        .and_then(|s| s.value.as_ref())
}

fn is_hidden(direct: Option<bool>, specs: Option<&[Specialization<bool>]>) -> bool {
    if let Some(hidden) = direct {
        return hidden;
    }
    specs.and_then(|specs| specs.iter().find(|s| s.appearance.is_none())).and_then(|s| s.value) == Some(true)
}

fn pick_fill<'a>(direct: Option<&'a FillValue>, specs: Option<&'a [Specialization<FillValue>]>) -> Option<&'a ComposerFill> {
    if let Some(direct) = direct {
        return match direct {
            FillValue::Object(fill) => Some(fill),
            FillValue::Keyword(_) => None,
        };
    }
    let objects: Vec<(&Option<String>, &ComposerFill)> = specs?
        .iter()
        .filter_map(|s| match &s.value {
            Some(FillValue::Object(fill)) => Some((&s.appearance, fill)),
            _ => None,
        })
        .collect();
    objects.iter().find(|(appearance, _)| appearance.is_none()).or(objects.first()).map(|(_, fill)| *fill)
}

/// `parseComposerColor`: `gray:`, `extended-gray:`, `srgb:`, `extended-srgb:` and `display-p3:` colors as CSS
/// `color()`, components clamped to 0–1.
fn parse_composer_color(raw: &str) -> Option<String> {
    let found = COLOR.captures(raw.trim())?;
    let space = found.get(1)?.as_str();
    let parts: Vec<&str> = found.get(2)?.as_str().split(',').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let values: Vec<f64> = parts.iter().map(|p| p.parse::<f64>().unwrap_or(f64::NAN)).collect();
    let gray = space == "gray" || space == "extended-gray";
    let expected = if gray { 2 } else { 4 };
    if values.len() != expected || values.iter().any(|n| !n.is_finite() || *n < -2.0 || *n > 4.0) {
        return None;
    }
    let rgb: Vec<String> =
        if gray { vec![values[0]; 3] } else { values[..3].to_vec() }.into_iter().map(|n| fmt_num(clamp(n, 0.0, 1.0))).collect();
    let alpha = fmt_num(clamp(values[expected - 1], 0.0, 1.0));
    let css = if space == "display-p3" { "display-p3" } else { "srgb" };
    Some(format!("color({css} {} / {alpha})", rgb.join(" ")))
}

#[derive(Debug, Clone)]
struct Fill {
    colors: Vec<String>,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

fn parse_composer_fill(fill: Option<&ComposerFill>) -> Option<Fill> {
    let fill = fill?;
    let single = fill.solid.as_ref().or(fill.automatic_gradient.as_ref()).filter(|s| !s.is_empty());
    let raw: Vec<String> = match single {
        Some(single) => vec![single.clone()],
        None => fill.linear_gradient.clone().unwrap_or_default(),
    };
    if raw.is_empty() {
        return None;
    }
    let colors = raw.iter().map(|c| parse_composer_color(c)).collect::<Option<Vec<_>>>()?;
    let orientation = fill.orientation.as_ref();
    let coord = |value: Option<f64>, fallback: f64| value.filter(|v| v.is_finite()).map(|v| clamp(v, -4.0, 4.0)).unwrap_or(fallback);
    let start = orientation.and_then(|o| o.start.as_ref());
    let stop = orientation.and_then(|o| o.stop.as_ref());
    Some(Fill {
        colors,
        x1: coord(start.and_then(|p| p.x), 0.5),
        y1: coord(start.and_then(|p| p.y), 0.0),
        x2: coord(stop.and_then(|p| p.x), 0.5),
        y2: coord(stop.and_then(|p| p.y), 1.0),
    })
}

struct Geometry {
    dims: Option<(u32, u32)>,
    scale: f64,
    tx: f64,
    ty: f64,
    fill: Option<Fill>,
}

struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Geometry {
    /// `composerLayerRect`: Icon Composer's canvas is 1024 points, top-down. Rasters of 256 pixels or more use their
    /// pixel size; smaller ones fit to 1024 so tiny images stay visible.
    fn rect(&self) -> Rect {
        let (base_w, base_h) = match self.dims {
            Some((w, h)) => {
                let longest = w.max(h) as f64;
                let fit = if longest >= 256.0 { 1.0 } else { COMPOSER_SOURCE_CANVAS / longest };
                (w as f64 * fit, h as f64 * fit)
            }
            None => (COMPOSER_SOURCE_CANVAS, COMPOSER_SOURCE_CANVAS),
        };
        let k = COMPOSER_CANVAS / COMPOSER_SOURCE_CANVAS;
        let w = clamp(base_w * self.scale * k, 1.0, COMPOSER_CANVAS * 4.0);
        let h = clamp(base_h * self.scale * k, 1.0, COMPOSER_CANVAS * 4.0);
        Rect { x: (COMPOSER_CANVAS - w) / 2.0 + self.tx * k, y: (COMPOSER_CANVAS - h) / 2.0 + self.ty * k, w, h }
    }
}

fn is_default_rect(rect: &Rect) -> bool {
    rect.x.abs() < 1e-3 && rect.y.abs() < 1e-3 && (rect.w - COMPOSER_CANVAS).abs() < 1e-3 && (rect.h - COMPOSER_CANVAS).abs() < 1e-3
}

fn gradient_markup(id: &str, fill: &Fill) -> String {
    let stops: String = fill
        .colors
        .iter()
        .enumerate()
        .map(|(i, color)| {
            format!(
                r#"<stop offset="{}" stop-color="{}"/>"#,
                fmt_num(i as f64 / (fill.colors.len() - 1) as f64),
                escape_xml_attr(color)
            )
        })
        .collect();
    let vertical = (fill.x1 - 0.5).abs() < 1e-4 && fill.y1.abs() < 1e-4 && (fill.x2 - 0.5).abs() < 1e-4 && (fill.y2 - 1.0).abs() < 1e-4;
    let coords = if vertical {
        r#"x2="0" y2="1""#.to_string()
    } else {
        format!(r#"x1="{}" y1="{}" x2="{}" y2="{}""#, fmt_num(fill.x1), fmt_num(fill.y1), fmt_num(fill.x2), fmt_num(fill.y2))
    };
    format!(r#"<linearGradient id="{}" {coords}>{stops}</linearGradient>"#, escape_xml_attr(id))
}

/// `renderComposerSvg`: the fill (no `rx`, so each client clips to its own corner curve), then the layers back to
/// front, each an `<image>` so its content stays in an inert image document, a filled layer as a mask.
fn render_composer_svg(layers: &[(Geometry, String)], root_fill: Option<&Fill>) -> String {
    let mut defs: Vec<String> = Vec::new();
    let mut body: Vec<String> = Vec::new();
    if let Some(fill) = root_fill {
        if fill.colors.len() > 1 {
            defs.push(gradient_markup("bg", fill));
            body.push(r#"<rect width="128" height="128" fill="url(#bg)"/>"#.into());
        } else {
            body.push(format!(r#"<rect width="128" height="128" fill="{}"/>"#, escape_xml_attr(&fill.colors[0])));
        }
    }
    for (index, (geometry, url)) in layers.iter().rev().enumerate() {
        let rect = geometry.rect();
        let pos = if is_default_rect(&rect) {
            r#"width="128" height="128""#.to_string()
        } else {
            format!(r#"x="{}" y="{}" width="{}" height="{}""#, fmt_num(rect.x), fmt_num(rect.y), fmt_num(rect.w), fmt_num(rect.h))
        };
        let image = format!(r#"<image {pos} href="{}"/>"#, escape_xml_attr(url));
        let Some(fill) = &geometry.fill else {
            body.push(image);
            continue;
        };
        let mask = format!("m{index}");
        defs.push(format!(
            r#"<mask id="{mask}" maskUnits="userSpaceOnUse" x="0" y="0" width="128" height="128" mask-type="alpha" style="mask-type:alpha">{image}</mask>"#
        ));
        if fill.colors.len() > 1 {
            let gradient = format!("f{index}");
            defs.push(gradient_markup(&gradient, fill));
            body.push(format!(r#"<rect width="128" height="128" fill="url(#{gradient})" mask="url(#{mask})"/>"#));
        } else {
            body.push(format!(r#"<rect width="128" height="128" fill="{}" mask="url(#{mask})"/>"#, escape_xml_attr(&fill.colors[0])));
        }
    }
    let defs = if defs.is_empty() { String::new() } else { format!("<defs>{}</defs>", defs.concat()) };
    let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">{defs}{}</svg>"#, body.concat());
    data_url("image/svg+xml", svg.as_bytes())
}

// ---------- storage ----------

/// `discover` with the machine's filesystem and resizer.
pub fn discover(directory: &Path) -> Option<Icon> {
    Scanner::default().discover(directory)
}

/// `refresh`: discover the project's icon in its canonical checkout, or, when that has none, in the active worktree
/// `directory`, and store it when it changed, returning the updated row's `project.updated` payload. Probing the
/// canonical checkout first keeps sessions in linked worktrees from trading the icon back and forth. A stored icon is
/// cleared only when every scan was complete and no override is set. The `global` project never gets one.
pub fn refresh(bus: &Bus, id: &str, directory: Option<&Path>) -> anyhow::Result<Option<Value>> {
    refresh_with(bus, &Scanner::default(), id, directory)
}

pub fn refresh_with(bus: &Bus, scanner: &Scanner, id: &str, directory: Option<&Path>) -> anyhow::Result<Option<Value>> {
    if id == crate::project::GLOBAL {
        return Ok(None);
    }
    let row: Option<(String, Option<String>, Option<String>)> = bus.db().with(|c| {
        c.query_row("SELECT worktree, icon_url, icon_url_override FROM project WHERE id = ?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()
    })?;
    let Some((worktree, current, override_url)) = row else { return Ok(None) };
    let primary = scanner.scan(Path::new(&worktree));
    let fallback = match directory {
        Some(directory) if primary.image.is_none() && directory != Path::new(&worktree) => Some(scanner.scan(directory)),
        _ => None,
    };
    let image = primary.image.clone().or_else(|| fallback.as_ref().and_then(|f| f.image.clone()));
    let url = match image {
        Some(image) => {
            if current.as_deref() == Some(image.url.as_str()) {
                return Ok(None);
            }
            Some(image.url)
        }
        None => {
            if current.as_deref().is_none_or(str::is_empty) || override_url.as_deref().is_some_and(|o| !o.is_empty()) {
                return Ok(None);
            }
            if !primary.complete || fallback.is_some_and(|f| !f.complete) {
                return Ok(None);
            }
            None
        }
    };
    bus.db().with(|c| {
        c.query_row("UPDATE project SET icon_url = ? WHERE id = ? RETURNING *", rusqlite::params![url, id], crate::project::project_json)
            .optional()
    })
}

/// `refreshStale`: once per [`DISCOVERY_VERSION`], every visible, unarchived project is discovered again (most
/// recently active first), each change published through `updated`. True when it ran.
pub fn refresh_stale(bus: &Bus, scanner: &Scanner, updated: &dyn Fn(Value)) -> anyhow::Result<bool> {
    if bus.db().kv_get(DISCOVERY_VERSION_KEY)?.and_then(|v| v.as_i64()) == Some(DISCOVERY_VERSION) {
        return Ok(false);
    }
    let ids: Vec<String> = bus.db().with(|c| {
        let mut s = c.prepare(
            "SELECT id FROM project WHERE id NOT LIKE 'scratch-%' AND time_archived IS NULL AND id <> ? ORDER BY time_active DESC, id ASC",
        )?;
        s.query_map([crate::project::GLOBAL], |r| r.get(0))?.collect()
    })?;
    for id in ids {
        match refresh_with(bus, scanner, &id, None) {
            Ok(Some(row)) => updated(row),
            Ok(None) => {}
            Err(error) => tracing::debug!(project = %id, %error, "project icon refresh failed"),
        }
    }
    bus.db().kv_set(DISCOVERY_VERSION_KEY, &Value::from(DISCOVERY_VERSION))?;
    Ok(true)
}

/// Projects whose icon refresh is in flight, so a burst of resolves runs one at a time per project.
static REFRESHING: Lazy<parking_lot::Mutex<HashSet<String>>> = Lazy::new(Default::default);

/// `persist` forks this: refresh in the background (one at a time per project), with the active worktree as the
/// fallback, and publish `project.updated` on a change.
pub fn spawn_refresh(bus: &Bus, id: &str, directory: &Path) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    if !REFRESHING.lock().insert(id.to_string()) {
        return;
    }
    let bus = bus.clone();
    let id = id.to_string();
    let directory = directory.to_path_buf();
    handle.spawn(async move {
        let published = bus.clone();
        let key = id.clone();
        let row = tokio::task::spawn_blocking(move || refresh(&bus, &id, Some(&directory))).await;
        REFRESHING.lock().remove(&key);
        if let Ok(Ok(Some(info))) = row {
            published.publish("project.updated", info, None);
        }
    });
}

/// `ProjectIcon.refreshStale` at the sweep's start (`Project.sweepNode`), in the background.
pub fn spawn_refresh_stale(bus: &Bus) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let bus = bus.clone();
    handle.spawn_blocking(move || {
        let published = bus.clone();
        if let Err(error) = refresh_stale(&bus, &Scanner::default(), &|row| {
            published.publish("project.updated", row, None);
        }) {
            tracing::error!(%error, "Project icon refresh failed");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aWZkAAAAASUVORK5CYII=";

    fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) {
        let path = path.as_ref();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn b64(content: impl AsRef<[u8]>) -> String {
        base64::engine::general_purpose::STANDARD.encode(content)
    }

    fn url(content: &str) -> String {
        format!("data:image/svg+xml;base64,{}", b64(content))
    }

    fn tiny_png() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(PNG).unwrap()
    }

    /// `makePng`: a noisy image that compresses badly, its left half clear when `transparent`.
    fn make_png(width: u32, height: u32, transparent: bool) -> Vec<u8> {
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([
                ((x * 13 + y * 7 + (x ^ y) * 3) & 255) as u8,
                ((x * 5 + y * 17 + (x & y) * 11) & 255) as u8,
                ((x * 19 + y * 3 + (x | y) * 7) & 255) as u8,
                if transparent && x < width / 2 { 0 } else { 255 },
            ])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn make_icns(chunks: &[(&str, &[u8])]) -> Vec<u8> {
        let total = 8 + chunks.iter().map(|(_, data)| 8 + data.len()).sum::<usize>();
        let mut out = b"icns".to_vec();
        out.extend((total as u32).to_be_bytes());
        for (tag, data) in chunks {
            out.extend(tag.as_bytes());
            out.extend(((8 + data.len()) as u32).to_be_bytes());
            out.extend(*data);
        }
        out
    }

    fn decode_svg(url: &str) -> String {
        assert!(url.starts_with(SVG_DATA_PREFIX), "{url}");
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(&url[SVG_DATA_PREFIX.len()..]).unwrap()).unwrap()
    }

    /// The icon's path with `/` separators.
    fn found(directory: &Path) -> Option<String> {
        discover(directory).map(|icon| icon.path.replace('\\', "/"))
    }

    fn layers(names: &[&str]) -> String {
        let layers: Vec<Value> = names.iter().map(|name| serde_json::json!({"image-name": name})).collect();
        serde_json::json!({"groups": [{"layers": layers}]}).to_string()
    }

    fn bus() -> Bus {
        Bus::new(oc_storage::Database::memory().unwrap())
    }

    fn insert(bus: &Bus, id: &str, worktree: &Path, icon_url: Option<&str>) {
        bus.db()
            .with(|c| {
                c.execute(
                    "INSERT INTO project (id, worktree, icon_url, sandboxes, time_created, time_updated) VALUES (?, ?, ?, '[]', 0, 0)",
                    rusqlite::params![id, worktree.display().to_string(), icon_url],
                )
            })
            .unwrap();
    }

    fn stored(bus: &Bus, id: &str) -> Option<String> {
        bus.db().with(|c| c.query_row("SELECT icon_url FROM project WHERE id = ?", [id], |r| r.get(0))).unwrap()
    }

    fn set(bus: &Bus, id: &str, sql: &str) {
        bus.db().with(|c| c.execute(&format!("UPDATE project SET {sql} WHERE id = ?"), [id])).unwrap();
    }

    fn icon_url(row: &Value) -> Option<&str> {
        row.get("icon").and_then(|icon| icon.get("url")).and_then(Value::as_str)
    }

    /// A filesystem whose listing of some directories is replaced.
    struct Listing<F: Fn(&Path) -> Option<std::io::Result<Vec<DirEntry>>> + Send + Sync>(F);

    impl<F: Fn(&Path) -> Option<std::io::Result<Vec<DirEntry>>> + Send + Sync> Fs for Listing<F> {
        fn read_dir(&self, dir: &Path) -> std::io::Result<Vec<DirEntry>> {
            (self.0)(dir).unwrap_or_else(|| RealFs.read_dir(dir))
        }
    }

    fn files(prefix: &str, count: usize, width: usize) -> Vec<DirEntry> {
        (0..count).map(|i| DirEntry { name: format!("{prefix}-{i:0width$}.txt"), kind: EntryKind::File }).collect()
    }

    // project-icon.test.ts "discovers the expected icon with a <kind>"
    #[test]
    fn discovers_the_expected_icon() {
        for kind in ["ranked appiconset", "escaping symlink", "oversized file"] {
            if kind == "escaping symlink" && cfg!(not(unix)) {
                continue;
            }
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("project");
            write(root.join("public/favicon.svg"), SVG);
            if kind == "ranked appiconset" {
                write(root.join("Assets.xcassets/AppIcon.appiconset/000.png"), "other");
                write(root.join("Assets.xcassets/AppIcon.appiconset/icon256.svg"), format!("{SVG} "));
            }
            #[cfg(unix)]
            if kind == "escaping symlink" {
                write(tmp.path().join("outside.svg"), "outside");
                std::fs::create_dir_all(root.join("assets")).unwrap();
                std::os::unix::fs::symlink(tmp.path().join("outside.svg"), root.join("assets/app-icon.svg")).unwrap();
            }
            if kind == "oversized file" {
                write(root.join("assets/app-icon.svg"), "x".repeat(64 * 1024 + 1));
            }
            let bus = bus();
            insert(&bus, "icons", &root, None);
            let row = refresh(&bus, "icons", None).unwrap().unwrap();
            let expected = if kind == "ranked appiconset" { url(&format!("{SVG} ")) } else { url(SVG) };
            assert_eq!(icon_url(&row), Some(expected.as_str()), "{kind}");
        }
    }

    // project-icon.test.ts "resolves in the background, preserves overrides, and only writes changed content" (the
    // background resolve is `resolving_a_project_stores_its_icon_in_the_background` in oc-backend)
    #[test]
    fn a_refresh_preserves_overrides_and_only_writes_changed_content() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path().join("favicon.svg"), SVG);
        let bus = bus();
        insert(&bus, "icons", tmp.path(), None);
        assert_eq!(icon_url(&refresh(&bus, "icons", None).unwrap().unwrap()), Some(url(SVG).as_str()));
        set(&bus, "icons", "icon_url_override = 'my-icon', icon_color = 'blue'");
        let before = crate::project::get(&bus, "icons").unwrap();
        assert_eq!(refresh(&bus, "icons", None).unwrap(), None);
        assert_eq!(crate::project::get(&bus, "icons").unwrap(), before);
        write(tmp.path().join("favicon.svg"), format!("{SVG} "));
        let changed = refresh(&bus, "icons", None).unwrap().unwrap();
        assert_ne!(icon_url(&changed), Some(url(SVG).as_str()));
        assert_eq!(changed["icon"]["override"], "my-icon");
        assert_eq!(changed["icon"]["color"], "blue");
    }

    // project-icon.test.ts "discovers <fixture> without a database"
    #[test]
    fn discovers_fixtures_without_a_database() {
        let fixtures: [(&str, &str, Option<&str>); 6] = [
            ("root Composer SVG", "AppIcon.icon/Assets/logo.svg", Some("AppIcon.icon/icon.json")),
            ("app Composer PNG", "app/AppIcon.icon/Assets/logo.png", Some("app/AppIcon.icon/icon.json")),
            ("assets Composer SVG", "assets/AppIcon.icon/Assets/logo.svg", Some("assets/AppIcon.icon/icon.json")),
            ("direct-child Xcode catalog", "OpenCode/Assets.xcassets/AppIcon.appiconset/icon128.svg", None),
            ("Windows nearest usable size", "resources/windows/icon-96.png", None),
            ("Scrawl oversized flat icon", "site/public/icon.svg", None),
        ];
        for (name, file, manifest) in fixtures {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path();
            if file.ends_with(".png") {
                write(base.join(file), tiny_png());
            } else {
                write(base.join(file), SVG);
            }
            if let Some(manifest) = manifest {
                write(base.join(manifest), layers(&[file.rsplit('/').next().unwrap()]));
            }
            if name == "Windows nearest usable size" {
                write(base.join("resources/windows/icon-128.png"), "x".repeat(65537));
                write(base.join("resources/windows/icon-32.png"), "other");
            }
            if name == "Scrawl oversized flat icon" {
                write(base.join("assets/app-icon.png"), "x".repeat(65537));
            }
            assert_eq!(found(base).as_deref(), Some(file), "{name}");
        }
    }

    // project-icon.test.ts "Composer backgrounds stay inert and malformed, oversized or escaping manifests fall through"
    #[test]
    fn composer_backgrounds_and_malformed_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let manifest = base.join("AppIcon.icon/icon.json");
        write(base.join("AppIcon.icon/Assets/logo.svg"), SVG);
        for fill in [
            serde_json::json!({"solid": "display-p3:0.075,0.063,0.063,1"}),
            serde_json::json!({"linear-gradient": ["gray:0.2,1", "srgb:0,0,0,1"]}),
        ] {
            write(
                &manifest,
                serde_json::json!({"fill": fill, "groups": [{"layers": [{"image-name": "logo.svg"}]}]}).to_string(),
            );
            let icon = discover(base).expect("Composer icon");
            let markup = decode_svg(&icon.url);
            assert!(markup.contains(&format!(r#"<image width="128" height="128" href="{}""#, url(SVG))), "{markup}");
            assert!(markup.contains("<rect"));
            assert!(icon.url.len() <= 65536);
        }
        for content in ["{".to_string(), "x".repeat(65537), layers(&["missing.svg"])] {
            write(&manifest, content);
            assert_eq!(discover(base), None);
        }
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            write(outside.path().join("icon.json"), layers(&["logo.svg"]));
            std::fs::remove_file(&manifest).unwrap();
            std::os::unix::fs::symlink(outside.path().join("icon.json"), &manifest).unwrap();
            assert_eq!(discover(base), None);
        }
    }

    // project-icon.test.ts "returns undefined without recording span failures when the directory is missing"
    #[test]
    fn a_missing_directory_has_no_icon() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = bus();
        insert(&bus, "missing-icons", &tmp.path().join("missing"), None);
        assert_eq!(refresh(&bus, "missing-icons", None).unwrap(), None);
    }

    // project-icon.test.ts "Composer SVG omits rx rounding and composites multi-layer bundles in painter's order"
    #[test]
    fn composer_layers_paint_back_to_front_without_rounding() {
        let tmp = tempfile::tempdir().unwrap();
        let front = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="1"/></svg>"#;
        let back = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="2" height="2"/></svg>"#;
        let hidden = r#"<svg xmlns="http://www.w3.org/2000/svg"><line x2="1"/></svg>"#;
        let bundle = tmp.path().join("AppIcon.icon");
        write(bundle.join("Assets/front.svg"), front);
        write(bundle.join("Assets/back.svg"), back);
        write(bundle.join("Assets/hidden.svg"), hidden);
        write(bundle.join("Assets/raster.png"), tiny_png());
        write(
            bundle.join("icon.json"),
            serde_json::json!({
                "fill-specializations": [
                    {"value": {
                        "linear-gradient": ["display-p3:0.2,0.3,0.4,1", "srgb:0.05,0.05,0.05,1"],
                        "orientation": {"start": {"x": 0.25, "y": 0}, "stop": {"x": 0.75, "y": 1}},
                    }},
                    {"appearance": "dark", "value": {"solid": "gray:0,1"}},
                ],
                "groups": [
                    {"hidden": true, "layers": [{"image-name": "hidden.svg"}]},
                    {"layers": [
                        {
                            "image-name-specializations": [{"value": "front.svg"}, {"appearance": "tinted", "value": "hidden.svg"}],
                            "fill": {"solid": "srgb:1,0.5,0,1"},
                            "position": {"scale": 0.5, "translation-in-points": [64, -32]},
                        },
                        {"image-name": "hidden.svg", "hidden": true},
                    ]},
                    {"layers": [
                        {"image-name": "raster.png"},
                        {"image-name": "back.svg", "fill": {"linear-gradient": ["display-p3:0.2,0.5,1.1,1", "extended-srgb:0,0.4,1,1"]}},
                    ]},
                ],
            })
            .to_string(),
        );
        let icon = discover(tmp.path()).expect("multi-layer Composer icon");
        assert_eq!(icon.path.replace('\\', "/"), "AppIcon.icon/Assets/front.svg");
        let markup = decode_svg(&icon.url);
        assert!(!markup.contains("rx="));
        assert!(markup.contains(r#"<rect width="128" height="128" fill="url(#bg)"/>"#), "{markup}");
        assert!(markup.contains(r#"x1="0.25" y1="0" x2="0.75" y2="1""#));
        assert!(markup.contains("color(display-p3 0.2 0.3 0.4 / 1)"));
        // Extended display-p3 above 1 clamps to 1.
        assert!(markup.contains("color(display-p3 0.2 0.5 1 / 1)"));
        assert!(markup.contains("color(srgb 1 0.5 0 / 1)"));
        // Scale 0.5 on the 128 canvas is 64x64, centered at (32, 32) and shifted by (64/8, -32/8).
        assert!(markup.contains(r#"x="40" y="28" width="64" height="64""#), "{markup}");
        assert!(!markup.contains(&b64(hidden)));
        let body = &markup[markup.find("</defs>").unwrap() + "</defs>".len()..];
        let back_at = body.find(r#"mask="url(#m0)""#).unwrap();
        let raster_at = body.find("data:image/png;base64,").unwrap();
        let front_at = body.find(r#"mask="url(#m2)""#).unwrap();
        assert!(back_at < raster_at && raster_at < front_at);
    }

    // project-icon.test.ts "Composer rejects asset symlink escaping the bundle and falls back on incomplete layers"
    #[test]
    fn composer_bundles_with_escaping_or_missing_layers_fall_through() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        write(base.join("secret.svg"), SVG);
        write(base.join("public/favicon.svg"), SVG);
        std::fs::create_dir_all(base.join("AppIcon.icon/Assets")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("secret.svg"), base.join("AppIcon.icon/Assets/escape.svg")).unwrap();
            write(base.join("AppIcon.icon/icon.json"), layers(&["escape.svg"]));
            assert_eq!(found(base).as_deref(), Some("public/favicon.svg"));
            std::fs::remove_file(base.join("AppIcon.icon/Assets/escape.svg")).unwrap();
        }
        // A missing foreground layer rejects the whole bundle rather than leaving only a background glow.
        write(base.join("AppIcon.icon/Assets/glow.svg"), SVG);
        write(
            base.join("AppIcon.icon/icon.json"),
            serde_json::json!({"groups": [{"layers": [{"image-name": "missing.png"}]}, {"layers": [{"image-name": "glow.svg"}]}]})
                .to_string(),
        );
        assert_eq!(found(base).as_deref(), Some("public/favicon.svg"));
    }

    // project-icon.test.ts "extracts embedded PNG chunks from .icns and ignores JP2, PackBits, and corrupt containers"
    #[test]
    fn extracts_png_chunks_from_icns() {
        let tmp = tempfile::tempdir().unwrap();
        let png16 = make_png(16, 16, false);
        let png32 = make_png(32, 32, false);
        let jp2 = [0x00, 0x00, 0x00, 0x0c, 0x6a, 0x50, 0x20, 0x20, 0x0d, 0x0a, 0x87, 0x0a];
        let icns = tmp.path().join("packaging/icon.icns");
        write(&icns, make_icns(&[("ic04", b"ARGBpackbitsdata"), ("ic12", &png16), ("ic08", &jp2), ("ic07", &png32)]));
        let picked = discover(tmp.path()).unwrap();
        assert_eq!(picked.path.replace('\\', "/"), "packaging/icon.icns");
        assert_eq!(picked.url, format!("data:image/png;base64,{}", b64(&png32)));
        // Bad magic, a truncated header, a zero-length chunk and an out-of-bounds chunk, without hanging.
        let zero = [0x69, 0x63, 0x6e, 0x73, 0, 0, 0, 16, 0x69, 0x63, 0x30, 0x37, 0, 0, 0, 0];
        let out_of_bounds = [0x69, 0x63, 0x6e, 0x73, 0, 0, 0, 16, 0x69, 0x63, 0x30, 0x37, 0, 0, 0x0f, 0xff];
        for bad in [&b"nope"[..], b"icns\0\0\0\x04", &zero, &out_of_bounds] {
            write(&icns, bad);
            assert_eq!(discover(tmp.path()), None);
        }
    }

    // project-icon.test.ts "downsamples oversized PNG files and Composer raster layers under the 64 KB data URL budget"
    #[test]
    fn downsamples_oversized_rasters() {
        let tmp = tempfile::tempdir().unwrap();
        let large = make_png(400, 400, true);
        assert!(large.len() > 50 * 1024, "{}", large.len());
        let flat_dir = tmp.path().join("flat");
        write(flat_dir.join("assets/app-icon.png"), &large);
        let flat = discover(&flat_dir).expect("downsampled PNG");
        assert_eq!(flat.path.replace('\\', "/"), "assets/app-icon.png");
        assert!(flat.url.starts_with("data:image/png;base64,"));
        assert!(flat.url.len() <= 64 * 1024);
        let composer_dir = tmp.path().join("composer");
        write(composer_dir.join("AppIcon.icon/Assets/layer.png"), &large);
        write(
            composer_dir.join("AppIcon.icon/icon.json"),
            serde_json::json!({
                "fill": {"solid": "display-p3:0.1,0.1,0.12,1"},
                "groups": [{"layers": [{"image-name": "layer.png", "position": {"scale": 2.56}}]}],
            })
            .to_string(),
        );
        let composed = discover(&composer_dir).expect("downsampled Composer icon");
        assert!(composed.url.len() <= 64 * 1024);
        let markup = decode_svg(&composed.url);
        assert!(markup.contains("color(display-p3 0.1 0.1 0.12 / 1)"));
        assert!(!markup.contains("rx="));
        // 400 * 2.56 * (128 / 1024) = 128: full bleed, from the size before downsampling.
        assert!(markup.contains(r#"<image width="128" height="128" href="data:image/png;base64,"#), "{markup}");
    }

    // project-icon.test.ts "discovers <fixture>"
    #[test]
    fn discovers_nested_and_probed_fixtures() {
        let svg = SVG.as_bytes().to_vec();
        let icns = make_icns(&[("ic07", &tiny_png())]);
        let fixtures: [(&str, &str, &[u8], Option<&str>); 9] = [
            ("depth-4 apps desktop icns", "apps/desktop/assets/icon.icns", &icns, None),
            (
                "depth-4 crates packaging Composer",
                "crates/demo/packaging/AppIcon.icon/Assets/m.svg",
                &svg,
                Some("crates/demo/packaging/AppIcon.icon/icon.json"),
            ),
            ("app/public favicon", "app/public/favicon.svg", &svg, None),
            ("public/icons logo", "public/icons/logo.svg", &svg, None),
            ("site/art favicon", "site/art/favicon.svg", &svg, None),
            ("website/public touch icon", "website/public/apple-touch-icon.png", &tiny_png(), None),
            ("ios Composer bundle", "ios/AppIcon.icon/Assets/m.svg", &svg, Some("ios/AppIcon.icon/icon.json")),
            ("non-literal Composer bundle", "assets/Custom.icon/Assets/m.svg", &svg, Some("assets/Custom.icon/icon.json")),
            ("Electron build/icon.png fixed probe", "build/icon.png", &tiny_png(), None),
        ];
        for (name, file, payload, manifest) in fixtures {
            let tmp = tempfile::tempdir().unwrap();
            write(tmp.path().join(file), payload);
            if let Some(manifest) = manifest {
                write(tmp.path().join(manifest), layers(&[file.rsplit('/').next().unwrap()]));
            }
            assert_eq!(found(tmp.path()).as_deref(), Some(file), "{name}");
        }
    }

    // project-icon.test.ts "ranks candidates globally by tier, depth, and repo-name match"
    #[test]
    fn ranks_candidates_by_tier_depth_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("acme");
        // Among depth-4 app icons, the one naming the repository beats a generic icon.icns.
        write(repo.join("apps/desktop/assets/icon.icns"), make_icns(&[("ic07", &tiny_png())]));
        write(repo.join("apps/sketch/assets/Acme.icon/Assets/m.svg"), SVG);
        write(repo.join("apps/sketch/assets/Acme.icon/icon.json"), layers(&["m.svg"]));
        write(repo.join("favicon.svg"), SVG);
        write(repo.join("public/logo.svg"), SVG);
        assert_eq!(found(&repo).as_deref(), Some("apps/sketch/assets/Acme.icon/Assets/m.svg"));
        // Within a depth: apple-touch-icon, then favicon.svg, favicon.png and logo.svg.
        let web = tmp.path().join("web");
        let steps: [(&str, &[u8]); 4] = [
            ("site/public/logo.svg", SVG.as_bytes()),
            ("site/public/favicon.png", &tiny_png()),
            ("site/public/favicon.svg", SVG.as_bytes()),
            ("site/public/apple-touch-icon.png", &tiny_png()),
        ];
        for (file, content) in steps {
            write(web.join(file), content);
            assert_eq!(found(&web).as_deref(), Some(file));
        }
        // A shallower web icon beats a better tier deeper down.
        write(web.join("favicon.svg"), SVG);
        assert_eq!(found(&web).as_deref(), Some("favicon.svg"));
        // App icon directories beat root web icons even when deeper.
        write(web.join("src-tauri/icons/icon.svg"), SVG);
        assert_eq!(found(&web).as_deref(), Some("src-tauri/icons/icon.svg"));
    }

    // project-icon.test.ts "skips excluded directories, dot-dirs, deep paths, and non-asset icon files"
    #[test]
    fn skips_excluded_hidden_deep_and_non_asset_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let icns = make_icns(&[("ic07", &tiny_png())]);
        for ignored in [
            "tools/sub/favicon.svg",
            "tools/app/AppIcon.icns",
            "research/exp/favicon.svg",
            "node_modules/pkg/favicon.svg",
            "target/debug/icon.icns",
            "build/nested/icon.icns",
            ".hidden/favicon.svg",
            "src/components/icon.svg",
            "a/b/c/d/icon.icns",
        ] {
            write(tmp.path().join(ignored), if ignored.ends_with(".icns") { icns.clone() } else { SVG.as_bytes().to_vec() });
        }
        assert_eq!(discover(tmp.path()), None);
    }

    // project-icon.test.ts "clears deleted icons when directory exists, keeps override/missing directory, and probes
    // active worktree"
    #[test]
    fn refresh_prefers_the_canonical_checkout_and_clears_only_what_it_saw_go() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("main");
        let linked = tmp.path().join("linked");
        std::fs::create_dir_all(&canonical).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        let main_svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="1" height="1"/></svg>"#;
        let linked_svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="2"/></svg>"#;
        write(linked.join("favicon.svg"), linked_svg);
        let bus = bus();
        insert(&bus, "wt-project", &canonical, None);
        // The canonical checkout has no icon yet: the active linked worktree's.
        let fallback = refresh(&bus, "wt-project", Some(&linked)).unwrap().unwrap();
        assert_eq!(icon_url(&fallback), Some(url(linked_svg).as_str()));
        // Once it has one, the canonical checkout's wins, so linked worktrees never trade it back and forth.
        write(canonical.join("favicon.svg"), main_svg);
        let primary = refresh(&bus, "wt-project", Some(&linked)).unwrap().unwrap();
        assert_eq!(icon_url(&primary), Some(url(main_svg).as_str()));
        assert_eq!(refresh(&bus, "wt-project", Some(&linked)).unwrap(), None);
        // With an override, deleted icons don't clear the stored one.
        std::fs::remove_file(linked.join("favicon.svg")).unwrap();
        std::fs::remove_file(canonical.join("favicon.svg")).unwrap();
        set(&bus, "wt-project", "icon_url_override = 'custom'");
        assert_eq!(refresh(&bus, "wt-project", Some(&linked)).unwrap(), None);
        // Without one, a missing canonical directory keeps it.
        set(&bus, "wt-project", "icon_url_override = NULL");
        std::fs::remove_dir_all(&canonical).unwrap();
        assert_eq!(refresh(&bus, "wt-project", None).unwrap(), None);
        // The canonical directory is back without an icon: cleared.
        std::fs::create_dir_all(&canonical).unwrap();
        let cleared = refresh(&bus, "wt-project", None).unwrap().unwrap();
        assert_eq!(icon_url(&cleared), None);
        assert_eq!(stored(&bus, "wt-project"), None);
        assert_eq!(refresh(&bus, "wt-project", None).unwrap(), None);
    }

    // project-icon.test.ts "refreshStale re-discovers active projects once per discovery version"
    #[test]
    fn refresh_stale_runs_once_per_discovery_version() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write(repo.join("app/public/favicon.svg"), SVG);
        let bus = bus();
        insert(&bus, "stale-project", &repo, None);
        insert(&bus, "scratch-0", &repo, None);
        let updated = Mutex::new(Vec::new());
        let record = |row: Value| updated.lock().unwrap().push(row["id"].as_str().unwrap().to_string());
        assert!(refresh_stale(&bus, &Scanner::default(), &record).unwrap());
        assert_eq!(*updated.lock().unwrap(), ["stale-project"]);
        assert_eq!(bus.db().kv_get(DISCOVERY_VERSION_KEY).unwrap(), Some(Value::from(DISCOVERY_VERSION)));
        assert!(!refresh_stale(&bus, &Scanner::default(), &record).unwrap());
        assert_eq!(*updated.lock().unwrap(), ["stale-project"]);
    }

    // project-icon.test.ts "emits project.updated when a previously discovered icon is deleted"
    #[tokio::test]
    async fn announces_an_icon_that_was_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = oc_util::fs::canonicalize(tmp.path()).unwrap().join("project");
        write(root.join("favicon.svg"), SVG);
        let bus = bus();
        let mut rx = bus.subscribe();
        async fn updated(rx: &mut tokio::sync::broadcast::Receiver<crate::bus::Event>) -> Value {
            let wait = async {
                loop {
                    let event = rx.recv().await.unwrap();
                    if event.kind == "project.updated" {
                        return event.data.clone();
                    }
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), wait).await.expect("project.updated")
        }
        let project = crate::project::resolve(&root).await;
        crate::project::persist(&bus, &project).unwrap();
        assert_eq!(updated(&mut rx).await["icon"]["url"], url(SVG));
        std::fs::remove_file(root.join("favicon.svg")).unwrap();
        crate::project::persist(&bus, &project).unwrap();
        assert_eq!(updated(&mut rx).await.get("icon"), None);
    }

    // project-icon.test.ts "downsamples an .icns container whose only PNG chunk exceeds 48 KB"
    #[test]
    fn downsamples_an_oversized_icns_chunk() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path().join("packaging/icon.icns"), make_icns(&[("ic08", &make_png(400, 400, true))]));
        let icon = discover(tmp.path()).expect("downsampled .icns icon");
        assert_eq!(icon.path.replace('\\', "/"), "packaging/icon.icns");
        assert!(icon.url.starts_with("data:image/png;base64,"));
        assert!(icon.url.len() <= 64 * 1024);
    }

    // project-icon.test.ts "Composer supports keyword string fills, automatic-gradient, extended-gray, and
    // hidden-specializations"
    #[test]
    fn composer_keyword_fills_and_hidden_specializations() {
        let tmp = tempfile::tempdir().unwrap();
        let visible = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="3"/></svg>"#;
        let dark_hidden = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="3" height="3"/></svg>"#;
        let hidden = r#"<svg xmlns="http://www.w3.org/2000/svg"><line x2="3"/></svg>"#;
        let bundle = tmp.path().join("AppIcon.icon");
        write(bundle.join("Assets/visible.svg"), visible);
        write(bundle.join("Assets/dark-hidden.svg"), dark_hidden);
        write(bundle.join("Assets/hidden.svg"), hidden);
        write(
            bundle.join("icon.json"),
            serde_json::json!({
                "fill-specializations": [
                    {"appearance": "dark", "value": "automatic"},
                    {"value": {"automatic-gradient": "extended-gray:0.25,1"}},
                ],
                "groups": [
                    {
                        "hidden-specializations": [{"value": true}, {"appearance": "dark", "value": false}],
                        "layers": [{"image-name": "hidden.svg"}],
                    },
                    {"layers": [
                        {"image-name": "visible.svg", "fill": "none"},
                        {
                            "image-name": "dark-hidden.svg",
                            "hidden-specializations": [{"appearance": "dark", "value": true}],
                            "fill-specializations": [{"appearance": "dark", "value": "system-dark"}],
                        },
                    ]},
                ],
            })
            .to_string(),
        );
        let markup = decode_svg(&discover(tmp.path()).expect("Composer icon with keyword fills").url);
        assert!(markup.contains(r#"<rect width="128" height="128" fill="color(srgb 0.25 0.25 0.25 / 1)"/>"#), "{markup}");
        assert!(markup.contains(&b64(visible)));
        assert!(markup.contains(&b64(dark_hidden)));
        assert!(!markup.contains(&b64(hidden)));
        assert!(!markup.contains("<mask"));
        // A keyword root fill alone gives the plain layer.
        write(
            bundle.join("icon.json"),
            serde_json::json!({"fill": "system-light", "groups": [{"layers": [{"image-name": "visible.svg", "fill": "automatic"}]}]})
                .to_string(),
        );
        assert_eq!(discover(tmp.path()).map(|icon| icon.url), Some(url(visible)));
    }

    // project-icon.test.ts "preserves icon_url on unreadable directory or unavailable/crashing resizer, clears on
    // clean deletion"
    #[test]
    fn keeps_the_stored_icon_when_a_read_or_the_resizer_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write(repo.join("assets/app-icon.png"), make_png(400, 400, true));
        let stored_url = "data:image/png;base64,c3RvcmVk";
        let bus = bus();
        insert(&bus, "preserve-on-error", &repo, Some(stored_url));
        let denied = || Some(Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
        // The project directory can't be listed (a permission or privacy prompt failure).
        let root = Listing(|_: &Path| denied());
        let scanner = Scanner { fs: &root, resizer: Some(&default_resizer) };
        assert_eq!(refresh_with(&bus, &scanner, "preserve-on-error", None).unwrap(), None);
        assert_eq!(stored(&bus, "preserve-on-error").as_deref(), Some(stored_url));
        // A directory under it can't be.
        let sub = Listing(|dir: &Path| if dir.ends_with("assets") { denied() } else { None });
        let scanner = Scanner { fs: &sub, resizer: Some(&default_resizer) };
        assert_eq!(refresh_with(&bus, &scanner, "preserve-on-error", None).unwrap(), None);
        assert_eq!(stored(&bus, "preserve-on-error").as_deref(), Some(stored_url));
        // No resizer for an oversized PNG.
        let scanner = Scanner { fs: &RealFs, resizer: None };
        assert_eq!(refresh_with(&bus, &scanner, "preserve-on-error", None).unwrap(), None);
        assert_eq!(stored(&bus, "preserve-on-error").as_deref(), Some(stored_url));
        // A resizer that crashes.
        let crashing = |_: &str, _: &str, _: &str, _: &oc_tools::tool::ImageLimits| -> Result<(String, String), ResizeError> {
            panic!("resizer crashed")
        };
        let scanner = Scanner { fs: &RealFs, resizer: Some(&crashing) };
        assert_eq!(refresh_with(&bus, &scanner, "preserve-on-error", None).unwrap(), None);
        assert_eq!(stored(&bus, "preserve-on-error").as_deref(), Some(stored_url));
        // The icon is deleted: cleared.
        std::fs::remove_file(repo.join("assets/app-icon.png")).unwrap();
        let cleared = refresh(&bus, "preserve-on-error", None).unwrap().unwrap();
        assert_eq!(icon_url(&cleared), None);
        assert_eq!(stored(&bus, "preserve-on-error"), None);
    }

    // project-icon.test.ts "finds ios appiconset past busy docs dir and never clears icon_url on a truncated walk"
    #[test]
    fn finds_icons_past_a_busy_directory_and_keeps_the_stored_icon_on_a_truncated_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("large-repo");
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6"/></svg>"#;
        write(repo.join("ios/App/Assets.xcassets/AppIcon.appiconset/icon.svg"), svg);
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        // 1,600 files in docs/, before ios/: the fixed probe and the entry budget still find ios/.
        let busy = Listing(|dir: &Path| dir.ends_with("docs").then(|| Ok(files("doc", 1600, 4))));
        let scanner = Scanner { fs: &busy, resizer: Some(&default_resizer) };
        assert_eq!(
            scanner.discover(&repo).map(|icon| icon.path.replace('\\', "/")).as_deref(),
            Some("ios/App/Assets.xcassets/AppIcon.appiconset/icon.svg")
        );
        // A walk truncated past the entry budget, with nothing found, keeps the stored icon.
        let huge = tmp.path().join("huge-repo");
        std::fs::create_dir_all(huge.join("docs")).unwrap();
        let stored_url = "data:image/png;base64,c3RvcmVk";
        let bus = bus();
        insert(&bus, "preserve-on-truncated-walk", &huge, Some(stored_url));
        let truncated = Listing(|dir: &Path| dir.ends_with("docs").then(|| Ok(files("file", 9000, 5))));
        let scanner = Scanner { fs: &truncated, resizer: Some(&default_resizer) };
        assert_eq!(refresh_with(&bus, &scanner, "preserve-on-truncated-walk", None).unwrap(), None);
        assert_eq!(stored(&bus, "preserve-on-truncated-walk").as_deref(), Some(stored_url));
    }

    #[test]
    fn gradient_stops_use_js_numbers() {
        let fill: ComposerFill =
            serde_json::from_value(serde_json::json!({"linear-gradient": ["gray:0.2,1", "srgb:0,0,0,1", "srgb:1,1,1,.5"]}))
                .unwrap();
        let markup = gradient_markup("bg", &parse_composer_fill(Some(&fill)).unwrap());
        assert!(markup.contains(r#"<stop offset="0" stop-color="color(srgb 0.2 0.2 0.2 / 1)"/><stop offset="0.5" stop-color="color(srgb 0 0 0 / 1)"/><stop offset="1" stop-color="color(srgb 1 1 1 / 0.5)"/>"#), "{markup}");
        let invalid: ComposerFill = serde_json::from_value(serde_json::json!({"solid": "srgb:2,0,0,1"})).unwrap();
        assert!(parse_composer_fill(Some(&invalid)).is_some());
        let out_of_range: ComposerFill = serde_json::from_value(serde_json::json!({"solid": "srgb:5,0,0,1"})).unwrap();
        assert!(parse_composer_fill(Some(&out_of_range)).is_none());
        assert_eq!(fmt_num(1.0 / 3.0), "0.33333");
        assert_eq!(fmt_num(-0.000001), "0");
        assert_eq!(fmt_num(40.0), "40");
    }
}
