//! `prompt/reference-completion.ts` (2.6.4, #71305): `@alias/…` completes files inside a configured reference, with
//! the server's own path flavour (POSIX, Windows drive or UNC) and `file://` URLs built for it.

use crate::api::types::FsEntry;
use crate::util::prompt_parse::{LineRange, parse_file_line_range};
use oc_codemode::host::HostValue;
use oc_codemode::path::{Flavour, Module};
use std::future::Future;

/// A server path module (`path.posix` or `path.win32`), with Node's semantics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ServerPath(Flavour);

impl ServerPath {
    pub fn win32(self) -> bool {
        self.0 == Flavour::Win32
    }

    pub fn sep(self) -> &'static str {
        self.0.sep()
    }

    fn module(self) -> Module {
        Module::new(self.0, if self.win32() { "C:\\" } else { "/" })
    }

    fn call(self, name: &str, args: &[&str]) -> HostValue {
        let args: Vec<HostValue> = args.iter().map(|a| HostValue::String(a.to_string())).collect();
        self.module().call(name, &args).unwrap_or(HostValue::Undefined)
    }

    fn string(self, name: &str, args: &[&str]) -> String {
        match self.call(name, args) {
            HostValue::String(s) => s,
            _ => String::new(),
        }
    }

    pub fn join(self, a: &str, b: &str) -> String {
        self.string("join", &[a, b])
    }

    pub fn resolve(self, a: &str, b: &str) -> String {
        self.string("resolve", &[a, b])
    }

    pub fn relative(self, from: &str, to: &str) -> String {
        self.string("relative", &[from, to])
    }

    pub fn is_absolute(self, p: &str) -> bool {
        matches!(self.call("isAbsolute", &[p]), HostValue::Bool(true))
    }
}

/// `serverPathFlavor`: the path module for a server's paths, inferred from one of its absolute paths.
pub fn server_path_flavor(directory: &str) -> ServerPath {
    let b = directory.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    let unc = directory.starts_with("\\\\");
    let slashes = b.len() >= 3 && b[0] == b'/' && b[1] == b'/' && b[2] != b'/';
    ServerPath(if drive || unc || slashes { Flavour::Win32 } else { Flavour::Posix })
}

/// `joinServerPath`.
pub fn join_server_path(directory: &str, relative: &str) -> String {
    server_path_flavor(directory).join(directory, relative)
}

fn escape_url_path(value: &str) -> String {
    value.replace('%', "%25").replace('\t', "%09").replace('\n', "%0A").replace('\r', "%0D")
}

/// `serverFileURL`: a `file://` URL for an absolute POSIX, Windows drive or UNC path on the server.
pub fn server_file_url(file: &str) -> String {
    let mut url = url::Url::parse("file:///").expect("file URL");
    if server_path_flavor(file).win32() {
        let normalized = file.replace('\\', "/");
        if let Some(rest) = normalized.strip_prefix("//") {
            let (host, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, "/"),
            };
            let _ = url.set_host(Some(host));
            url.set_path(&escape_url_path(path));
            return url.to_string();
        }
        url.set_path(&format!("/{}", escape_url_path(&normalized)));
        return url.to_string();
    }
    url.set_path(&escape_url_path(file).replace('\\', "%5C"));
    url.to_string()
}

/// `mentionSearchBase`: the search base of an `@` query, without a complete `#start(-end)` suffix, or a bare
/// trailing `#` while a range is typed.
pub fn mention_search_base(query: &str) -> String {
    let base = parse_file_line_range(query).0;
    if base.len() > 1 && base.ends_with('#') { base[..base.len() - 1].to_string() } else { base }
}

/// A configured reference as completion sees it.
pub trait ReferenceEntry {
    fn name(&self) -> &str;
    fn hidden(&self) -> bool;
}

impl ReferenceEntry for crate::api::types::ReferenceInfo {
    fn name(&self) -> &str {
        &self.name
    }
    fn hidden(&self) -> bool {
        self.hidden
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReferenceMatch<'a, T> {
    pub reference: &'a T,
    /// `@alias/…` lists inside the reference; a bare `@alias` stays the alias.
    pub nested: bool,
    pub subquery: String,
    pub line_range: Option<LineRange>,
}

/// `matchReferenceQuery`: an `@` query against the visible references.
pub fn match_reference_query<'a, T: ReferenceEntry>(query: &str, references: &'a [T]) -> Option<ReferenceMatch<'a, T>> {
    let line_range = parse_file_line_range(query).1;
    let base = mention_search_base(query);
    let visible: Vec<&T> = references.iter().filter(|r| !r.hidden()).collect();
    if let Some(exact) = visible.iter().find(|r| r.name() == base) {
        return Some(ReferenceMatch { reference: exact, nested: false, subquery: String::new(), line_range });
    }
    let nested = visible.into_iter().filter(|r| base.starts_with(&format!("{}/", r.name()))).max_by_key(|r| r.name().len())?;
    Some(ReferenceMatch { reference: nested, nested: true, subquery: base[nested.name().len() + 1..].to_string(), line_range })
}

/// `resolveReferenceFile`: an entry listed inside a reference as its alias-prefixed display path and its server path;
/// a path that leaves the reference is refused.
pub fn resolve_reference_file(root: &str, alias: &str, entry: &FsEntry) -> Option<(String, String)> {
    let flavor = server_path_flavor(root);
    let trimmed = if flavor.win32() {
        entry.path.strip_prefix(".\\").or_else(|| entry.path.strip_prefix("./")).unwrap_or(&entry.path)
    } else {
        entry.path.strip_prefix("./").unwrap_or(&entry.path)
    };
    if trimmed.is_empty() || flavor.is_absolute(trimmed) {
        return None;
    }
    let resolved = flavor.resolve(root, trimmed);
    let relative = flavor.relative(root, &resolved);
    if relative.is_empty() || relative == ".." || relative.starts_with(&format!("..{}", flavor.sep())) || flavor.is_absolute(&relative) {
        return None;
    }
    let normalized = if flavor.win32() { relative.replace('\\', "/") } else { relative.clone() };
    let clean = normalized.trim_start_matches('/');
    if clean.is_empty() {
        return None;
    }
    let directory = entry.kind == "directory";
    let suffix = if directory && !clean.ends_with('/') { format!("{clean}/") } else { clean.to_string() };
    let server_relative = if directory { format!("{relative}{}", flavor.sep()) } else { relative };
    Some((format!("{alias}/{suffix}"), flavor.join(root, &server_relative)))
}

struct Direct {
    name: String,
    rel: String,
    abs: String,
    kind: String,
}

fn list_direct_entries(flavor: ServerPath, location: &str, current: &str, reference: &str, items: &[FsEntry]) -> Vec<Direct> {
    items
        .iter()
        .filter_map(|item| {
            let abs = flavor.resolve(location, &item.path);
            let direct = flavor.relative(current, &abs);
            if direct.is_empty() || direct == "." || direct == ".." || direct.contains(flavor.sep()) || flavor.is_absolute(&direct) {
                return None;
            }
            let rel = flavor.relative(reference, &abs);
            if rel.is_empty() || rel == ".." || rel.starts_with(&format!("..{}", flavor.sep())) || flavor.is_absolute(&rel) {
                return None;
            }
            Some(Direct { name: direct, rel, abs, kind: item.kind.clone() })
        })
        .collect()
}

/// One `/api/fs/list` answer: the location's directory and its entries.
pub type Listing = anyhow::Result<(String, Vec<FsEntry>)>;

fn file_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::api::ApiError>().is_some_and(|a| a.tag == "FileNotFoundError")
}

/// `listReferenceEntries`: the entries inside a reference, walked through real directory listings in the active
/// location (never another location, a symlink or a workspace file). `None` when listing fails.
pub async fn list_reference_entries<F, Fut>(mut list: F, location: &str, reference: &str, subquery: &str, limit: usize) -> Option<Vec<FsEntry>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Listing>,
{
    let flavor = server_path_flavor(reference);
    let slash = subquery.rfind('/');
    let raw_subdir = slash.map(|i| &subquery[..i]).unwrap_or("");
    let leaf = slash.map(|i| &subquery[i + 1..]).unwrap_or(subquery).to_lowercase();
    if !raw_subdir.is_empty() && flavor.is_absolute(raw_subdir) {
        return Some(vec![]);
    }
    let raw: Vec<&str> = if raw_subdir.is_empty() {
        vec![]
    } else if flavor.win32() {
        raw_subdir.split(['\\', '/']).collect()
    } else {
        raw_subdir.split('/').collect()
    };
    if raw.contains(&"..") {
        return Some(vec![]);
    }
    let segments: Vec<&str> = raw.into_iter().filter(|s| !s.is_empty() && *s != ".").collect();
    let or_location = |dir: String| if dir.is_empty() { location.to_string() } else { dir };
    let (dir, data) = list(reference.to_string()).await.ok()?;
    let mut current = reference.to_string();
    let mut entries = list_direct_entries(flavor, &or_location(dir), &current, reference, &data);
    for segment in segments {
        let Some(next) = entries.iter().find(|e| e.kind == "directory" && e.name == segment).map(|e| e.abs.clone()) else {
            return Some(vec![]);
        };
        match list(next.clone()).await {
            Ok((dir, data)) => {
                current = next;
                entries = list_direct_entries(flavor, &or_location(dir), &current, reference, &data);
            }
            Err(e) => return if file_not_found(&e) { Some(vec![]) } else { None },
        }
    }
    Some(
        entries
            .into_iter()
            .filter(|e| leaf.is_empty() || e.name.to_lowercase().contains(&leaf))
            .take(limit)
            .map(|e| FsEntry { path: if e.kind == "directory" { format!("{}{}", e.rel, flavor.sep()) } else { e.rel }, kind: e.kind })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct R(&'static str, bool);
    impl ReferenceEntry for R {
        fn name(&self) -> &str {
            self.0
        }
        fn hidden(&self) -> bool {
            self.1
        }
    }

    fn refs() -> Vec<R> {
        vec![R("home", false), R("docs", false), R("secret", true)]
    }

    fn m(q: &str) -> Option<(&'static str, bool, String, Option<LineRange>)> {
        let r = refs();
        match_reference_query(q, &r).map(|m| (m.reference.0, m.nested, m.subquery, m.line_range))
    }

    /// `reference-completion.test.ts` "preserves bare alias, routes nested @alias/ queries, and strips ranges + trailing #".
    #[test]
    fn bare_alias_nested_queries_and_ranges() {
        assert_eq!(m("home"), Some(("home", false, String::new(), None)));
        assert_eq!(m("home#10-20"), Some(("home", false, String::new(), Some((10, Some(20))))));
        assert_eq!(m("home/"), Some(("home", true, String::new(), None)));
        assert_eq!(m("home/guides/intro.md#12-20"), Some(("home", true, "guides/intro.md".into(), Some((12, Some(20))))));
        assert_eq!(m("home/guides/intro.md#"), Some(("home", true, "guides/intro.md".into(), None)));
        assert_eq!(mention_search_base("home/guides/intro.md#bad"), "home/guides/intro.md#bad");
        assert_eq!(mention_search_base("#"), "#");
    }

    /// "respects hidden references and exact alias boundaries".
    #[test]
    fn hidden_references_and_alias_boundaries() {
        assert_eq!(m("secret"), None);
        assert_eq!(m("secret/"), None);
        assert_eq!(m("homepage"), None);
        assert_eq!(m("homepage/index.ts"), None);
    }

    fn entry(path: &str, kind: &str) -> FsEntry {
        FsEntry { path: path.into(), kind: kind.into() }
    }

    fn pair(a: &str, b: &str) -> Option<(String, String)> {
        Some((a.into(), b.into()))
    }

    /// "handles POSIX, Windows drive, and UNC paths and rejects escapes".
    #[test]
    fn posix_windows_and_unc_paths() {
        assert_ne!(server_path_flavor("/srv/docs"), server_path_flavor("C:\\srv\\docs"));
        assert_eq!(join_server_path("/srv/docs", "a/b.ts"), "/srv/docs/a/b.ts");
        assert_eq!(join_server_path("C:\\srv\\docs", "a\\b.ts"), "C:\\srv\\docs\\a\\b.ts");

        assert_eq!(resolve_reference_file("/Users/alice/notes", "home", &entry("sub/", "directory")), pair("home/sub/", "/Users/alice/notes/sub/"));
        assert_eq!(resolve_reference_file("/Users/alice/notes", "home", &entry("a\\b.txt", "file")), pair("home/a\\b.txt", "/Users/alice/notes/a\\b.txt"));
        assert_eq!(resolve_reference_file("C:\\Users\\dev\\docs", "win", &entry("src\\", "directory")), pair("win/src/", "C:\\Users\\dev\\docs\\src\\"));
        assert_eq!(resolve_reference_file("\\\\server\\share\\docs", "unc", &entry("sub\\a.md", "file")), pair("unc/sub/a.md", "\\\\server\\share\\docs\\sub\\a.md"));
        assert_eq!(resolve_reference_file("/Users/alice/notes", "home", &entry("../secret.txt", "file")), None);
        assert_eq!(resolve_reference_file("/Users/alice/notes", "home", &entry("/etc/passwd", "file")), None);
        assert_eq!(resolve_reference_file("C:\\Users\\dev\\docs", "win", &entry("..\\secret.txt", "file")), None);

        assert_eq!(server_file_url("/srv/docs/a b#1?2%3.md"), "file:///srv/docs/a%20b%231%3F2%253.md");
        assert_eq!(server_file_url("/srv/docs/tab\tcr\rlf\n.txt"), "file:///srv/docs/tab%09cr%0Dlf%0A.txt");
        assert_eq!(server_file_url("/srv/docs/back\\slash.txt"), "file:///srv/docs/back%5Cslash.txt");
        assert_eq!(server_file_url("C:\\Users\\dev\\docs\\a b.md"), "file:///C:/Users/dev/docs/a%20b.md");
        assert_eq!(server_file_url("\\\\server\\share\\docs\\a b.md"), "file://server/share/docs/a%20b.md");
        assert_eq!(server_file_url("//server/share/docs/a b.md"), "file://server/share/docs/a%20b.md");
    }

    /// "walks POSIX and Windows slash-suffixed directory entries in active location and blocks escapes/symlinks".
    #[test]
    fn walks_directory_entries_and_blocks_escapes() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let posix = |path: String| {
            calls.lock().unwrap().push(path.clone());
            let data = if path == "/refs/home/guides" {
                vec![entry("../refs/home/guides/intro.md", "file")]
            } else {
                vec![entry("../refs/home/guides/", "directory"), entry("../refs/home/README.md", "file"), entry("../other/leak.txt", "file")]
            };
            async move { Ok(("/project".to_string(), data)) }
        };
        let run = |q: &str| rt.block_on(list_reference_entries(posix, "/project", "/refs/home", q, 20));
        assert_eq!(run(""), Some(vec![entry("guides/", "directory"), entry("README.md", "file")]));
        assert_eq!(run("guides/in"), Some(vec![entry("guides/intro.md", "file")]));
        // Symlinked directories are left out of `/api/fs/list`, so the walk never descends into one.
        assert_eq!(run("link/"), Some(vec![]));
        assert!(!calls.lock().unwrap().iter().any(|p| p == "/refs/home/link"));
        assert_eq!(run("../etc/passwd"), Some(vec![]));
        assert!(!calls.lock().unwrap().iter().any(|p| p.contains("etc")));

        let win = |_: String| async { Ok(("C:\\proj".to_string(), vec![entry("..\\refs\\docs\\src\\", "directory"), entry("..\\refs\\docs\\README.md", "file")])) };
        let listed = rt.block_on(list_reference_entries(win, "C:\\proj", "C:\\refs\\docs", "", 20));
        assert_eq!(listed, Some(vec![entry("src\\", "directory"), entry("README.md", "file")]));
    }
}
