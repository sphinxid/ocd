//! What an npm package spec installs (`Npm.installs`, 2.5.1 #69172): npm-package-arg 13.0.2 with hosted-git-info
//! 9.0.3, validate-npm-package-name 7.0.2 and semver 7.8.5's loose range check, as far as `installs` reads them.
//!
//! `plugin.use` checks this, not the spec as written: a registry package's name (for an alias, the real package's),
//! a local source's absolute path, or a Git or URL source as npm records it (`github:acme/plugin`, `git+https://…`).

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Alias,
    Registry,
    File,
    Directory,
    Git,
    Remote,
}

#[derive(Debug, Clone)]
struct Spec {
    kind: Kind,
    name: Option<String>,
    raw_spec: String,
    fetch_spec: Option<String>,
    save_spec: Option<String>,
}

/// What `pkg` installs, or `None` where npm can't parse it (npm-package-arg throws). `cwd` stands for
/// `process.cwd()`, which npm resolves a relative local spec against.
pub fn installs(pkg: &str, cwd: &Path) -> Option<String> {
    installs_from(pkg, &Where { cwd, home: &std::env::home_dir().unwrap_or_else(|| PathBuf::from("/")) })
}

/// The directories npm resolves local specs against: the working directory and, for `~/`, the home directory.
struct Where<'a> {
    cwd: &'a Path,
    home: &'a Path,
}

fn installs_from(pkg: &str, cwd: &Where) -> Option<String> {
    let result = npa(pkg, cwd)?;
    // npm only aliases registry packages, as `name@npm:<spec>`.
    let spec = if result.kind == Kind::Alias { npa(&result.raw_spec[4..], cwd)? } else { result };
    match spec.kind {
        Kind::Registry | Kind::Alias => spec.name,
        Kind::File | Kind::Directory => spec.fetch_spec,
        Kind::Git | Kind::Remote => spec.save_spec,
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

static IS_URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(?:git[+])?[a-z]+:"));
static IS_GIT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[^@]+@[^:.]+\.[^:]+:.+$"));
static IS_FILE_TYPE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[.](?:tgz|tar\.gz|tar)$"));
static IS_PORT_NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i):[0-9]+(/|$)"));
static GIT_SSH: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^git\+ssh://([^:#]+:[^#]+(?:\.git)?)(?:#(.*))?$"));

fn has_slashes(s: &str) -> bool {
    if cfg!(windows) { s.contains(['\\', '/']) } else { s.contains('/') }
}

fn is_file_spec(spec: &str) -> bool {
    if spec.is_empty() {
        return false;
    }
    if spec.to_lowercase().starts_with("file:") {
        return true;
    }
    let first = spec.chars().next();
    let drive = {
        let mut chars = spec.chars();
        matches!((chars.next(), chars.next()), (Some(c), Some(':')) if c.is_ascii_alphabetic())
    };
    spec.starts_with('.') || spec.starts_with("~/") || first == Some('/') || (cfg!(windows) && first == Some('\\')) || drive
}

fn npa(arg: &str, cwd: &Where) -> Option<Spec> {
    // Skip a possible leading `@`.
    let name_ends_at = arg.char_indices().skip(1).find(|(_, c)| *c == '@').map(|(i, _)| i);
    let name_part = name_ends_at.map_or(arg, |i| &arg[..i]);
    let (name, spec): (Option<&str>, String) = if IS_URL.is_match(arg) {
        (None, arg.to_string())
    } else if IS_GIT.is_match(arg) {
        (None, format!("git+ssh://{arg}"))
    } else if !name_part.starts_with('@') && (has_slashes(name_part) || IS_FILE_TYPE.is_match(name_part)) {
        (None, arg.to_string())
    } else if let Some(i) = name_ends_at {
        let spec = &arg[i + 1..];
        (Some(name_part), if spec.is_empty() { "*".into() } else { spec.to_string() })
    } else if valid_package_name(arg) {
        (Some(arg), "*".into())
    } else {
        (None, arg.to_string())
    };
    resolve(name, spec, cwd)
}

fn resolve(name: Option<&str>, spec: String, cwd: &Where) -> Option<Spec> {
    // `Result.setName` throws for a name npm wouldn't accept.
    if let Some(name) = name.filter(|n| !n.is_empty())
        && !valid_package_name(name)
    {
        return None;
    }
    let res = Spec { kind: Kind::Registry, name: name.map(String::from), raw_spec: spec.clone(), fetch_spec: None, save_spec: None };
    if is_file_spec(&spec) {
        return from_file(res, cwd);
    }
    if spec.to_lowercase().starts_with("npm:") {
        return from_alias(res, cwd);
    }
    if let Some(hosted) = hosted::from_url(&spec) {
        return from_hosted_git(res, hosted);
    }
    if !spec.is_empty() && IS_URL.is_match(&spec) {
        return from_url(res);
    }
    if !spec.is_empty() && (has_slashes(&spec) || IS_FILE_TYPE.is_match(&spec)) {
        return from_file(res, cwd);
    }
    from_registry(res)
}

fn from_alias(mut res: Spec, cwd: &Where) -> Option<Spec> {
    let sub = npa(&res.raw_spec[4..], cwd)?;
    if sub.kind != Kind::Registry || sub.name.is_none() {
        // Nested aliases, aliases of anything but a registry package, and aliases without a name all throw.
        return None;
    }
    res.kind = Kind::Alias;
    Some(res)
}

fn from_registry(mut res: Spec) -> Option<Spec> {
    let spec = res.raw_spec.trim().to_string();
    // A version or range, or else a tag, which may not hold anything `encodeURIComponent` encodes.
    if !semver::valid_range_loose(&spec) && encode_uri_component(&spec) != spec {
        return None;
    }
    res.kind = Kind::Registry;
    res.fetch_spec = Some(spec);
    Some(res)
}

fn from_hosted_git(mut res: Spec, hosted: hosted::Hosted) -> Option<Spec> {
    res.kind = Kind::Git;
    res.save_spec = hosted.to_string();
    set_git_attrs(hosted.committish.as_deref())?;
    Some(res)
}

fn from_url(mut res: Spec) -> Option<Spec> {
    let mut raw = res.raw_spec.clone();
    res.save_spec = Some(raw.clone());
    if raw.starts_with("git+ssh:") {
        // scp-style Git specifiers aren't URLs; a username before the `:` is required, and digits there are a port.
        if let Some(m) = GIT_SSH.captures(&raw)
            && !IS_PORT_NUMBER.is_match(&m[1])
        {
            res.kind = Kind::Git;
            set_git_attrs(m.get(2).map(|c| c.as_str()))?;
            res.fetch_spec = Some(m[1].to_string());
            return Some(res);
        }
    } else if raw.starts_with("git+file://") {
        raw = raw.replace('\\', "/");
    }
    let url = url::Url::parse(&raw).ok()?;
    match url.scheme() {
        "git" | "git+http" | "git+https" | "git+rsync" | "git+ftp" | "git+file" | "git+ssh" => {
            res.kind = Kind::Git;
            set_git_attrs(url.fragment())?;
        }
        "http" | "https" => {
            res.kind = Kind::Remote;
            res.fetch_spec = res.save_spec.clone();
        }
        _ => return None,
    }
    Some(res)
}

/// `setGitAttrs`: `None` where npm-package-arg throws (two committishes, two ranges, two paths, or a committish with
/// a range).
fn set_git_attrs(committish: Option<&str>) -> Option<()> {
    let Some(committish) = committish.filter(|c| !c.is_empty()) else { return Some(()) };
    let (mut commit, mut range, mut subdir) = (String::new(), String::new(), false);
    for part in committish.split("::") {
        if !part.contains(':') {
            if !range.is_empty() || !commit.is_empty() {
                return None;
            }
            commit = part.to_string();
            continue;
        }
        let mut pieces = part.split(':');
        let name = pieces.next().unwrap_or_default();
        let value = pieces.next();
        match name {
            "semver" => {
                if !commit.is_empty() || !range.is_empty() {
                    return None;
                }
                range = match value {
                    Some(value) => decode_uri_component(value)?,
                    None => "undefined".into(),
                };
            }
            "path" => {
                if subdir {
                    return None;
                }
                subdir = true;
            }
            _ => {}
        }
    }
    Some(())
}

fn from_file(mut res: Spec, cwd: &Where) -> Option<Spec> {
    res.kind = if IS_FILE_TYPE.is_match(&res.raw_spec) { Kind::File } else { Kind::Directory };
    let mut raw = path_to_file_url(&res.raw_spec);
    if raw.starts_with("file:/") {
        // `file://path` → `file:/path`.
        if raw.len() > 7 && raw.starts_with("file://") && !raw[7..].starts_with('/') {
            raw = format!("file:/{}", &raw[5..]);
        }
        // `file:/../path` → `file:../path`, for one or three leading slashes.
        static DOTS: LazyLock<Regex> = LazyLock::new(|| re(r"^/{1,3}\.\.?(/|$)"));
        static PREFIX: LazyLock<Regex> = LazyLock::new(|| re(r"^file:/{1,3}"));
        if DOTS.is_match(&raw[5..]) {
            raw = PREFIX.replace(&raw, "file:").into_owned();
        }
    }
    let where_ = absolute(cwd.cwd);
    let base = format!("{}/", path_to_file_url(&where_.to_string_lossy()));
    let resolved_url = url::Url::parse(&base).ok()?.join(&raw).ok()?;
    let spec_url = url::Url::parse(&raw).ok()?;
    let mut spec_path = decode_uri_component(spec_url.path())?;
    let mut resolved_path = decode_uri_component(resolved_url.path())?;
    if cfg!(windows) {
        static DRIVE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^/+([a-z]:/)"));
        spec_path = DRIVE.replace(&spec_path, "$1").into_owned();
        resolved_path = DRIVE.replace(&resolved_path, "$1").into_owned();
    }
    // `~` is the home directory.
    if spec_path == "/~" || spec_path.starts_with("/~/") {
        resolved_path = resolve_path(cwd.home, spec_path.get(3..).unwrap_or("")).to_string_lossy().into_owned();
    }
    res.fetch_spec = Some(resolve_path(&where_, &resolved_path).to_string_lossy().into_owned());
    Some(res)
}

/// npm-package-arg's `pathToFileURL`: Node's path character escapes, without resolving.
fn path_to_file_url(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 5);
    for c in s.chars() {
        match c {
            '\0' => out.push_str("%00"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            ' ' => out.push_str("%20"),
            '"' => out.push_str("%22"),
            '#' => out.push_str("%23"),
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '[' => out.push_str("%5B"),
            '\\' if cfg!(windows) => out.push('/'),
            '\\' => out.push_str("%5C"),
            ']' => out.push_str("%5D"),
            '^' => out.push_str("%5E"),
            '|' => out.push_str("%7C"),
            '~' => out.push_str("%7E"),
            c => out.push(c),
        }
    }
    if out.starts_with("file:") { out } else { format!("file:{out}") }
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize(path)
    } else {
        normalize(&std::env::current_dir().unwrap_or_default().join(path))
    }
}

/// `path.resolve(base, p)`, lexically.
pub fn resolve_path(base: &Path, p: &str) -> PathBuf {
    normalize(&absolute(base).join(p))
}

/// Resolves `.` and `..` without touching the file system, as `path.resolve` does.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `decodeURIComponent`: `None` where it throws `URIError` (a stray `%` or bytes that aren't UTF-8).
fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// validate-npm-package-name's `validForOldPackages`: no errors (warnings such as capitals are fine).
fn valid_package_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name.starts_with('-') || name.starts_with('_') {
        return false;
    }
    if name.trim() != name {
        return false;
    }
    let lower = name.to_lowercase();
    if lower == "node_modules" || lower == "favicon.ico" {
        return false;
    }
    if encode_uri_component(name) != name {
        // A scoped name, `@user/package`, may hold its one `/`.
        if let Some(scoped) = name.strip_prefix('@')
            && let Some((user, pkg)) = scoped.split_once('/')
            && !user.is_empty()
            && !pkg.is_empty()
            && !pkg.contains('/')
        {
            return !pkg.starts_with('.') && encode_uri_component(user) == user && encode_uri_component(pkg) == pkg;
        }
        return false;
    }
    true
}

mod hosted {
    //! hosted-git-info 9.0.3's `fromUrl` and `toString`.

    use super::decode_uri_component;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Host {
        Github,
        Bitbucket,
        Gitlab,
        Gist,
        Sourcehut,
    }

    impl Host {
        fn name(self) -> &'static str {
            match self {
                Host::Github => "github",
                Host::Bitbucket => "bitbucket",
                Host::Gitlab => "gitlab",
                Host::Gist => "gist",
                Host::Sourcehut => "sourcehut",
            }
        }

        fn domain(self) -> &'static str {
            match self {
                Host::Github => "github.com",
                Host::Bitbucket => "bitbucket.org",
                Host::Gitlab => "gitlab.com",
                Host::Gist => "gist.github.com",
                Host::Sourcehut => "git.sr.ht",
            }
        }

        fn protocols(self) -> &'static [&'static str] {
            match self {
                Host::Github => &["git:", "http:", "git+ssh:", "git+https:", "ssh:", "https:"],
                Host::Bitbucket | Host::Gitlab => &["git+ssh:", "git+https:", "ssh:", "https:"],
                Host::Gist => &["git:", "git+ssh:", "git+https:", "ssh:", "https:"],
                Host::Sourcehut => &["git+ssh:", "https:"],
            }
        }

        const ALL: [Host; 5] = [Host::Github, Host::Bitbucket, Host::Gitlab, Host::Gist, Host::Sourcehut];

        fn by_shortcut(protocol: &str) -> Option<Host> {
            Self::ALL.into_iter().find(|h| protocol.strip_suffix(':') == Some(h.name()))
        }

        fn by_domain(hostname: &str) -> Option<Host> {
            let hostname = hostname.strip_prefix("www.").unwrap_or(hostname);
            Self::ALL.into_iter().find(|h| h.domain() == hostname)
        }
    }

    /// `GitHost.#protocols`: the name of the representation each protocol defaults to, and whether it carries auth.
    fn protocol(protocol: &str) -> Option<(Option<&'static str>, bool)> {
        match protocol {
            "git+ssh:" | "ssh:" => Some((Some("sshurl"), false)),
            "git+https:" => Some((Some("https"), true)),
            "git:" | "http:" | "https:" | "git+http:" => Some((None, true)),
            other => Host::by_shortcut(other).map(|h| (Some(h.name()), false)),
        }
    }

    #[derive(Debug, Clone)]
    pub struct Hosted {
        host: Host,
        user: Option<String>,
        auth: Option<String>,
        project: String,
        pub committish: Option<String>,
        default: String,
    }

    impl Hosted {
        /// `toString({ noGitPlus: false, noCommittish: false })`; `None` where the representation has no template.
        pub fn to_string(&self) -> Option<String> {
            let hash = self.committish.as_deref().filter(|c| !c.is_empty()).map(|c| format!("#{c}")).unwrap_or_default();
            let user = self.user.as_deref().unwrap_or("null");
            let project = &self.project;
            let domain = self.host.domain();
            let auth = self.auth.as_deref().filter(|a| !a.is_empty()).map(|a| format!("{a}@")).unwrap_or_default();
            let gist = self.host == Host::Gist;
            let sshurl = || {
                if gist {
                    format!("git+ssh://git@{domain}/{project}.git{hash}")
                } else {
                    format!("git+ssh://git@{domain}/{user}/{project}.git{hash}")
                }
            };
            Some(match self.default.as_str() {
                "shortcut" if gist => format!("gist:{project}{hash}"),
                "shortcut" => format!("{}:{user}/{project}{hash}", self.host.name()),
                "https" if gist => format!("git+https://{domain}/{project}.git{hash}"),
                "https" if self.host == Host::Sourcehut => format!("https://{domain}/{user}/{project}{hash}"),
                "https" => format!("git+https://{auth}{domain}/{user}/{project}.git{hash}"),
                "git" if gist => format!("git://{domain}/{project}.git{hash}"),
                "git" if self.host == Host::Github => format!("git://{auth}{domain}/{user}/{project}.git{hash}"),
                "git" => return None,
                // `sshurl`, or a representation the host has no method for.
                _ => sshurl(),
            })
        }
    }

    fn is_github_shorthand(arg: &str) -> bool {
        let first_hash = arg.find('#');
        let first_slash = arg.find('/');
        let second_slash = first_slash.and_then(|s| arg[s + 1..].find('/').map(|i| i + s + 1));
        let first_colon = arg.find(':');
        let first_space = arg.find(char::is_whitespace);
        let first_at = arg.find('@');
        let after_hash = |i: Option<usize>| i.is_none() || first_hash.is_some_and(|h| i.unwrap_or(0) > h);
        let has_slash = first_slash.is_some_and(|s| s > 0);
        let does_not_end_with_slash = match first_hash {
            Some(h) => h == 0 || arg.as_bytes()[h - 1] != b'/',
            None => !arg.ends_with('/'),
        };
        after_hash(first_space)
            && has_slash
            && does_not_end_with_slash
            && !arg.starts_with('.')
            && after_hash(first_at)
            && after_hash(first_colon)
            && after_hash(second_slash)
    }

    /// `lastIndexOfBefore(str, char, beforeChar)`.
    fn last_index_of_before(s: &str, c: char, before: char) -> Option<usize> {
        let end = s.find(before).unwrap_or(s.len());
        s[..end].rfind(c)
    }

    fn correct_protocol(arg: &str) -> String {
        let first_colon = arg.find(':');
        let proto = first_colon.map_or("", |i| &arg[..i + 1]);
        if protocol(proto).is_some() {
            return arg.to_string();
        }
        if let Some(i) = first_colon
            && arg[i..].starts_with("://")
        {
            return arg.to_string();
        }
        if let Some(at) = arg.find('@') {
            // `<foo>:<bar>@<baz>` is a git+ssh URL; `git@github.com:npm/x.git` stays.
            return if first_colon.is_none_or(|c| at > c) { format!("git+ssh://{arg}") } else { arg.to_string() };
        }
        match first_colon {
            Some(i) => format!("{}//{}", &arg[..i + 1], &arg[i + 1..]),
            None => format!("//{arg}"),
        }
    }

    fn correct_url(giturl: &str) -> String {
        let mut giturl = giturl.to_string();
        let first_at = last_index_of_before(&giturl, '@', '#');
        let last_colon = last_index_of_before(&giturl, ':', '#');
        if let Some(colon) = last_colon
            && first_at.is_none_or(|at| colon > at)
        {
            giturl.replace_range(colon..colon + 1, "/");
        }
        if last_index_of_before(&giturl, ':', '#').is_none() && !giturl.contains("//") {
            giturl = format!("git+ssh://{giturl}");
        }
        giturl
    }

    struct Parsed {
        protocol: String,
        hostname: String,
        pathname: String,
        hash: String,
        username: String,
        password: String,
    }

    fn parse_url(giturl: &str) -> Option<Parsed> {
        let with_protocol = correct_protocol(giturl);
        let url = url::Url::parse(&with_protocol).or_else(|_| url::Url::parse(&correct_url(&with_protocol))).ok()?;
        Some(Parsed {
            protocol: format!("{}:", url.scheme()),
            hostname: url.host_str().unwrap_or_default().to_string(),
            pathname: url.path().to_string(),
            hash: url.fragment().filter(|f| !f.is_empty()).map(|f| format!("#{f}")).unwrap_or_default(),
            username: url.username().to_string(),
            password: url.password().unwrap_or_default().to_string(),
        })
    }

    struct Segments {
        user: Option<String>,
        project: String,
        /// `None` stands for JavaScript's `undefined`, which `decodeURIComponent` turns into `"undefined"`.
        committish: Option<String>,
    }

    fn strip_git(project: &str) -> String {
        project.strip_suffix(".git").unwrap_or(project).to_string()
    }

    fn extract(host: Host, parsed: &Parsed) -> Option<Segments> {
        let hash = parsed.hash.get(1..).unwrap_or_default().to_string();
        let parts: Vec<&str> = parsed.pathname.split('/').collect();
        let part = |i: usize| parts.get(i).copied().filter(|p| !p.is_empty());
        match host {
            Host::Github => {
                let (user, project, kind) = (part(1), parts.get(2).copied(), part(3));
                if kind.is_some_and(|k| k != "tree") {
                    return None;
                }
                let committish = if kind.is_none() { Some(hash) } else { parts.get(4).map(|c| c.to_string()) };
                let project = project.map(strip_git).filter(|p| !p.is_empty())?;
                Some(Segments { user: Some(user?.to_string()), project, committish })
            }
            Host::Bitbucket | Host::Sourcehut => {
                let aux = parts.get(3).copied();
                if aux == Some(if host == Host::Bitbucket { "get" } else { "archive" }) {
                    return None;
                }
                let project = parts.get(2).copied().map(strip_git).filter(|p| !p.is_empty())?;
                Some(Segments { user: Some(part(1)?.to_string()), project, committish: Some(hash) })
            }
            Host::Gitlab => {
                let path = parsed.pathname.get(1..).unwrap_or_default();
                if path.contains("/-/") || path.contains("/archive.tar.gz") {
                    return None;
                }
                let mut segments: Vec<&str> = path.split('/').collect();
                let project = strip_git(segments.pop().unwrap_or_default());
                let user = segments.join("/");
                if user.is_empty() || project.is_empty() {
                    return None;
                }
                Some(Segments { user: Some(user), project, committish: Some(hash) })
            }
            Host::Gist => {
                if parts.get(3).copied() == Some("raw") {
                    return None;
                }
                let (user, project) = match part(2) {
                    Some(project) => (part(1).map(String::from), project.to_string()),
                    None => (None, part(1)?.to_string()),
                };
                Some(Segments { user, project: strip_git(&project), committish: Some(hash) })
            }
        }
    }

    /// `GitHost.fromUrl(giturl, { noGitPlus: true, noCommittish: true })`.
    pub fn from_url(giturl: &str) -> Option<Hosted> {
        if giturl.is_empty() {
            return None;
        }
        let corrected = if is_github_shorthand(giturl) { format!("github:{giturl}") } else { giturl.to_string() };
        let parsed = parse_url(&corrected)?;
        let shortcut = Host::by_shortcut(&parsed.protocol);
        let host = shortcut.or_else(|| Host::by_domain(&parsed.hostname))?;
        let auth = (protocol(&parsed.protocol).is_some_and(|(_, auth)| auth)
            && (!parsed.username.is_empty() || !parsed.password.is_empty()))
        .then(|| {
            let password = if parsed.password.is_empty() { String::new() } else { format!(":{}", parsed.password) };
            format!("{}{password}", parsed.username)
        });
        if shortcut.is_some() {
            let mut pathname = parsed.pathname.strip_prefix('/').unwrap_or(&parsed.pathname);
            // Auth is ignored for shortcuts.
            if let Some(at) = pathname.find('@') {
                pathname = &pathname[at + 1..];
            }
            let (user, project) = match pathname.rfind('/') {
                Some(slash) => {
                    let user = decode_uri_component(&pathname[..slash])?;
                    (Some(user).filter(|u| !u.is_empty()), decode_uri_component(&pathname[slash + 1..])?)
                }
                None => (None, decode_uri_component(pathname)?),
            };
            let committish = match parsed.hash.get(1..).filter(|h| !h.is_empty()) {
                Some(hash) => Some(decode_uri_component(hash)?),
                None => None,
            };
            return Some(Hosted { host, user, auth, project: strip_git(&project), committish, default: "shortcut".into() });
        }
        if !host.protocols().contains(&parsed.protocol.as_str()) {
            return None;
        }
        let segments = extract(host, &parsed)?;
        let user = match segments.user {
            Some(user) if !user.is_empty() => Some(decode_uri_component(&user)?),
            other => other,
        };
        let project = decode_uri_component(&segments.project)?;
        let committish = decode_uri_component(segments.committish.as_deref().unwrap_or("undefined"))?;
        let default = protocol(&parsed.protocol)
            .and_then(|(name, _)| name)
            .map(String::from)
            .unwrap_or_else(|| parsed.protocol.trim_end_matches(':').to_string());
        Some(Hosted { host, user, auth, project, committish: Some(committish), default })
    }
}

mod semver {
    //! semver 7.8.5's `validRange(range, { loose: true })`, as a yes or no.

    use super::re;
    use regex::Regex;
    use std::sync::LazyLock;

    const NIL: &str = "[0-9]+";
    const NUMID: &str = "0|[1-9][0-9]*";
    const NONNUM: &str = "[0-9]*[a-zA-Z-][a-zA-Z0-9-]*";

    fn build() -> String {
        String::from(r"(?:\+([a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)*))")
    }
    fn prerelease_loose() -> String {
        let id = format!("(?:{NONNUM}|{NIL})");
        format!(r"(?:-?({id}(?:\.{id})*))")
    }
    fn prerelease() -> String {
        let id = format!("(?:{NONNUM}|{NUMID})");
        format!(r"(?:-({id}(?:\.{id})*))")
    }
    fn loose_plain() -> String {
        format!(r"[v=\s]*({NIL})\.({NIL})\.({NIL}){}?{}?", prerelease_loose(), build())
    }
    fn xrange_plain(loose: bool) -> String {
        let id = if loose { format!("{NIL}|x|X|\\*") } else { format!("{NUMID}|x|X|\\*") };
        let pre = if loose { prerelease_loose() } else { prerelease() };
        format!(r"[v=\s]*({id})(?:\.({id})(?:\.({id})(?:{pre})?{}?)?)?", build())
    }
    const GTLT: &str = "((?:<|>)?=?)";

    static BUILD: LazyLock<Regex> = LazyLock::new(|| re(&build()));
    static HYPHEN: LazyLock<Regex> =
        LazyLock::new(|| re(&format!(r"^\s*({})\s+-\s+({})\s*$", xrange_plain(true), xrange_plain(true))));
    static COMPARATOR_TRIM: LazyLock<Regex> =
        LazyLock::new(|| re(&format!(r"(\s*){GTLT}\s*({}|{})", loose_plain(), xrange_plain(false))));
    static TILDE_TRIM: LazyLock<Regex> = LazyLock::new(|| re(r"(\s*)(?:~>?)\s+"));
    static CARET_TRIM: LazyLock<Regex> = LazyLock::new(|| re(r"(\s*)(?:\^)\s+"));
    static TILDE: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"^(?:~>?){}$", xrange_plain(true))));
    static CARET: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"^(?:\^){}$", xrange_plain(true))));
    static XRANGE: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"^{GTLT}\s*{}$", xrange_plain(true))));
    static STAR: LazyLock<Regex> = LazyLock::new(|| re(r"(<|>)?=?\s*\*"));
    static COMPARATOR: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"^{GTLT}\s*({})$|^$", loose_plain())));
    static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));

    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

    fn safe_numbers(captures: &regex::Captures, groups: &[usize]) -> bool {
        groups.iter().filter_map(|&g| captures.get(g)).all(|m| {
            let s = m.as_str();
            !s.bytes().all(|b| b.is_ascii_digit()) || s.parse::<u64>().is_ok_and(|n| n <= MAX_SAFE_INTEGER)
        })
    }

    fn is_x(id: Option<&str>) -> bool {
        id.is_none_or(|id| id.is_empty() || id.eq_ignore_ascii_case("x") || id == "*")
    }

    /// A comparator as `Comparator` parses it in loose mode: `Ok(false)` where the loose filter drops it, an error
    /// where `SemVer` throws (more than 256 characters, or a number past `MAX_SAFE_INTEGER`), which fails the range.
    fn comparator(comp: &str) -> Result<bool, ()> {
        let comp = WHITESPACE.replace_all(comp.trim(), " ");
        let Some(c) = COMPARATOR.captures(&comp) else { return Ok(false) };
        match c.get(2) {
            None => Ok(true),
            Some(version) if version.as_str().trim().len() <= 256 && safe_numbers(&c, &[3, 4, 5]) => Ok(true),
            Some(_) => Err(()),
        }
    }

    /// Whether one whitespace-free token of a range survives `parseRange` (carets, tildes, X-ranges and stars
    /// replaced, then the loose filter).
    fn token(token: &str) -> Result<bool, ()> {
        let comp = BUILD.replace(token, "").into_owned();
        let checked = |c: &regex::Captures, groups: &[usize]| if safe_numbers(c, groups) { Ok(true) } else { Err(()) };
        if let Some(c) = CARET.captures(&comp).or_else(|| TILDE.captures(&comp)) {
            return checked(&c, &[1, 2, 3]);
        }
        if let Some(c) = XRANGE.captures(&comp) {
            let (major, minor, patch) = (c.get(2).map(|m| m.as_str()), c.get(3).map(|m| m.as_str()), c.get(4).map(|m| m.as_str()));
            // `invalidXRangeOrder` leaves the token as it is.
            let invalid_order = (is_x(major) && !is_x(minor)) || (is_x(minor) && patch.is_some_and(|p| !p.is_empty()) && !is_x(patch));
            if !invalid_order {
                return checked(&c, &[2, 3, 4]);
            }
        }
        comparator(&STAR.replace(comp.trim(), ""))
    }

    pub fn valid_range_loose(range: &str) -> bool {
        let raw = WHITESPACE.replace_all(range.trim(), " ").into_owned();
        let mut any = false;
        for part in raw.split("||") {
            let part = BUILD.replace_all(part.trim(), "").into_owned();
            if HYPHEN.is_match(&part) {
                any = true;
                continue;
            }
            let part = COMPARATOR_TRIM.replace_all(&part, "$1$2$3").into_owned();
            let part = TILDE_TRIM.replace_all(&part, "$1~").into_owned();
            let part = CARET_TRIM.replace_all(&part, "$1^").into_owned();
            for t in part.split(' ') {
                match token(t) {
                    Ok(survives) => any |= survives,
                    Err(()) => return false,
                }
            }
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cwd() -> PathBuf {
        if cfg!(windows) { PathBuf::from("C:\\work\\project") } else { PathBuf::from("/work/project") }
    }

    fn installs(pkg: &str) -> Option<String> {
        super::installs(pkg, &cwd())
    }

    #[test]
    fn registry_packages_install_their_name() {
        assert_eq!(installs("@acme/approved").as_deref(), Some("@acme/approved"));
        assert_eq!(installs("@acme/approved@1.2.3").as_deref(), Some("@acme/approved"));
        assert_eq!(installs("@acme/approved@^1.2").as_deref(), Some("@acme/approved"));
        assert_eq!(installs("opencode-foo@latest").as_deref(), Some("opencode-foo"));
        assert_eq!(installs("opencode-foo@>=1.0.0 <2").as_deref(), Some("opencode-foo"));
        assert_eq!(installs("opencode-foo").as_deref(), Some("opencode-foo"));
        // An alias installs the package it names.
        assert_eq!(installs("alias@npm:@acme/approved@1.2.3").as_deref(), Some("@acme/approved"));
        assert_eq!(installs("my-alias@npm:opencode-acme-cli").as_deref(), Some("opencode-acme-cli"));
        assert_eq!(installs("@acme/approved@npm:evil-pkg").as_deref(), Some("evil-pkg"));
    }

    #[test]
    fn specs_npm_cannot_parse_install_nothing() {
        // A tag may not hold anything encodeURIComponent encodes, unless it is a range.
        assert_eq!(installs("@acme/approved@bad tag"), None);
        assert_eq!(installs("x@npm:npm:y"), None);
        assert_eq!(installs("x@npm:file:./y"), None);
        assert_eq!(installs("x@npm:github:a/b"), None);
        assert_eq!(installs("Bad Name@1"), None);
        assert_eq!(installs("node_modules@1"), None);
        assert_eq!(installs("github:a/b#one::two"), None);
        assert_eq!(installs("ftp://example.com/x.tgz"), None);
    }

    #[test]
    fn git_and_url_sources_install_what_npm_records() {
        assert_eq!(installs("acme/plugin").as_deref(), Some("github:acme/plugin"));
        assert_eq!(installs("acme-evil/pwn").as_deref(), Some("github:acme-evil/pwn"));
        assert_eq!(installs("github:acme/plugin#v1").as_deref(), Some("github:acme/plugin#v1"));
        assert_eq!(installs("https://github.com/acme/repo").as_deref(), Some("git+https://github.com/acme/repo.git"));
        assert_eq!(installs("git+https://github.com/acme/repo.git").as_deref(), Some("git+https://github.com/acme/repo.git"));
        assert_eq!(installs("git+https://github.com/acme/../evil/repo.git").as_deref(), Some("git+https://github.com/evil/repo.git"));
        assert_eq!(installs("git@github.com:acme/repo.git").as_deref(), Some("git+ssh://git@github.com/acme/repo.git"));
        assert_eq!(installs("gitlab:group/sub/proj").as_deref(), Some("gitlab:group/sub/proj"));
        assert_eq!(installs("https://gitlab.com/group/proj.git").as_deref(), Some("git+https://gitlab.com/group/proj.git"));
        assert_eq!(installs("git+https://evil.com/.corp.com/x.git").as_deref(), Some("git+https://evil.com/.corp.com/x.git"));
        assert_eq!(installs("@acme/approved@git+https://evil.example/pwn.git").as_deref(), Some("git+https://evil.example/pwn.git"));
        assert_eq!(installs("@acme/approved@https://evil.example/pwn.tgz").as_deref(), Some("https://evil.example/pwn.tgz"));
        assert_eq!(installs("git+ssh://git@host.example:acme/x.git#main").as_deref(), Some("git+ssh://git@host.example:acme/x.git#main"));
    }

    #[test]
    fn local_sources_install_their_absolute_path() {
        let cwd = cwd();
        let at = |p: &str| Some(resolve_path(&cwd, p).to_string_lossy().into_owned());
        assert_eq!(installs("pwn@./x"), at("x"));
        assert_eq!(installs("./plugins/a"), at("plugins/a"));
        assert_eq!(installs("pwn@acme-evil.tgz"), at("acme-evil.tgz"));
        assert_eq!(installs("pwn@@acme/approved"), at("@acme/approved"));
        assert_eq!(installs("file:../other"), at("../other"));
        if !cfg!(windows) {
            assert_eq!(installs("file:/tmp/evil").as_deref(), Some("/tmp/evil"));
            assert_eq!(installs("@acme/approved@file:/tmp/evil").as_deref(), Some("/tmp/evil"));
            // npm escapes `%` before parsing the URL, so an escape stays as written.
            assert_eq!(installs("file:///tmp/a%20b").as_deref(), Some("/tmp/a%20b"));
        }
    }

    /// `tests/fixtures/npm-package-arg-13.0.2.json`: what upstream's own npm-package-arg 13.0.2 (from the 2.5.1
    /// checkout, under bun) installs for each spec, `Npm.installs` as 2.5.1 has it, in `/work/project` with the home
    /// directory `/home/user`; `null` where it throws.
    #[cfg(unix)]
    #[test]
    fn matches_npm_package_arg() {
        let corpus: Vec<(String, Option<String>)> =
            serde_json::from_str(include_str!("../tests/fixtures/npm-package-arg-13.0.2.json")).unwrap();
        let place = Where { cwd: Path::new("/work/project"), home: Path::new("/home/user") };
        let mut failures = Vec::new();
        for (spec, expected) in &corpus {
            let actual = installs_from(spec, &place);
            if &actual != expected {
                failures.push(format!("{spec:?}: expected {expected:?}, got {actual:?}"));
            }
        }
        assert!(failures.is_empty(), "{} of {} differ:\n{}", failures.len(), corpus.len(), failures.join("\n"));
    }

    #[test]
    fn loose_ranges() {
        for range in ["*", "", "1.2.3", "^1.2", "~1", "1.x", ">= 1.2.3 < 2", "1 - 2", "v1.2.3", "1.2.3+build", "x || bad"] {
            assert!(semver::valid_range_loose(range), "{range}");
        }
        for range in ["bad tag", "a b", "^ foo", "x.1", "99999999999999999.0.0 junk"] {
            assert!(!semver::valid_range_loose(range), "{range}");
        }
    }
}
