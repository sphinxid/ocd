//! Ripgrep adapter and binary locator (`core/src/ripgrep.ts`, `core/src/ripgrep/binary.ts`).

use std::path::{Path, PathBuf};
use std::process::Stdio;

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::Mutex;

use crate::util::js;

pub const VERSION: &str = "16.0.0";
const ERROR_BYTES: usize = 8 * 1024;
pub const MAX_SUBMATCHES: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RipgrepError {
    /// `Ripgrep.Error`.
    Failed(String),
    /// `Ripgrep.InvalidPatternError` (rg stderr, trimmed).
    InvalidPattern(String),
    /// `Ripgrep.InvalidGlobError` (#63960): rg's description of a filename glob it cannot parse.
    InvalidGlob(String),
}

impl std::fmt::Display for RipgrepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RipgrepError::Failed(m) | RipgrepError::InvalidPattern(m) | RipgrepError::InvalidGlob(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submatch {
    pub text: String,
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepMatch {
    /// Path relative to the search cwd (normalized).
    pub path: String,
    pub line: u64,
    pub offset: u64,
    pub text: String,
    pub submatches: Vec<Submatch>,
}

pub struct GlobInput<'a> {
    pub cwd: &'a Path,
    pub pattern: &'a str,
    pub limit: usize,
    pub hidden: bool,
    pub follow: bool,
}

pub struct GrepInput<'a> {
    pub cwd: &'a Path,
    pub pattern: &'a str,
    pub file: Option<&'a str>,
    pub include: Option<&'a str>,
    pub literal: bool,
    pub case_sensitive: Option<bool>,
    pub limit: usize,
}

pub struct FindInput<'a> {
    pub cwd: &'a Path,
    pub pattern: &'a str,
    pub limit: usize,
    pub exclude: &'a [String],
    pub hidden: bool,
    pub follow: bool,
}

/// `normalizePath`: strip leading `./` and slashes; `\` becomes `/` only where it is the separator (Windows). A POSIX
/// file name may hold backslashes, which stay (2.6.4, #70867).
pub fn normalize_path(value: &str) -> String {
    let path = if cfg!(windows) { value.replace('\\', "/") } else { value.to_string() };
    let mut v = path.as_str();
    while let Some(rest) = v.strip_prefix("./") {
        v = rest;
    }
    v.trim_start_matches('/').to_string()
}

fn is_invalid_pattern(stderr: &str) -> bool {
    stderr.contains("regex parse error") || stderr.contains("error parsing regex")
}

pub fn glob_args(pattern: &str, hidden: bool, follow: bool) -> Vec<String> {
    let mut args = vec!["--no-config".to_string(), "--files".into()];
    if hidden {
        args.push("--hidden".into());
    }
    if follow {
        args.push("--follow".into());
    }
    args.push(format!("--glob={pattern}"));
    if !hidden {
        args.push("--glob=!**/.*".into());
    }
    args.push("--glob=!**/.git/**".into());
    args.push(".".into());
    args
}

pub fn find_args(pattern: &str, exclude: &[String], hidden: bool, follow: bool) -> Vec<String> {
    let mut args = vec!["--no-config".to_string(), "--files".into()];
    if hidden {
        args.push("--hidden".into());
    }
    if follow {
        args.push("--follow".into());
    }
    if pattern != "*" {
        args.push(format!("--glob={pattern}"));
    }
    for ex in exclude {
        args.push(format!("--glob=!{ex}"));
    }
    args.push("--glob=!**/.git/**".into());
    args.push(".".into());
    args
}

pub fn grep_args(input: &GrepInput<'_>) -> Vec<String> {
    let mut args = vec!["--no-config".to_string(), "--json".into(), "--hidden".into(), "--no-messages".into()];
    if input.literal {
        args.push("--fixed-strings".into());
    }
    if input.case_sensitive == Some(false) {
        args.push("--ignore-case".into());
    }
    if let Some(include) = input.include {
        args.push(format!("--glob={include}"));
    }
    args.push("--glob=!**/.git/**".into());
    args.push("--".into());
    args.push(input.pattern.to_string());
    args.push(input.file.unwrap_or(".").to_string());
    args
}

/// `rawText`: rg reports data that is not valid UTF-8 as base64 `bytes` instead of `text` (#62249).
fn raw_text(data: Option<&Value>) -> Option<String> {
    let data = data?;
    if let Some(text) = data.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.get("bytes")?.as_str()?).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parse one `rg --json` line; `Ok(None)` for non-match records.
pub fn parse_grep_line(line: &str) -> Result<Option<GrepMatch>, RipgrepError> {
    let json: Value = serde_json::from_str(line).map_err(|_| RipgrepError::Failed("Invalid ripgrep JSON output".into()))?;
    if json.get("type").and_then(Value::as_str) != Some("match") {
        return Ok(None);
    }
    let invalid = || RipgrepError::Failed("Invalid ripgrep match output".into());
    let data = json.get("data").ok_or_else(invalid)?;
    let path = raw_text(data.get("path")).ok_or_else(invalid)?;
    let lines = data.get("lines").ok_or_else(invalid)?;
    raw_text(Some(lines)).ok_or_else(invalid)?;
    let line = data.get("line_number").and_then(Value::as_u64).filter(|n| *n > 0).ok_or_else(invalid)?;
    let offset = data.get("absolute_offset").and_then(Value::as_u64).ok_or_else(invalid)?;
    let mut submatches = Vec::new();
    for sub in data.get("submatches").and_then(Value::as_array).ok_or_else(invalid)? {
        submatches.push(Submatch {
            text: raw_text(sub.get("match")).ok_or_else(invalid)?,
            start: sub.get("start").and_then(Value::as_u64).ok_or_else(invalid)?,
            end: sub.get("end").and_then(Value::as_u64).ok_or_else(invalid)?,
        });
    }
    let text = preview(lines, submatches.first().map_or(0, |s| s.start as usize)).ok_or_else(invalid)?;
    submatches.truncate(MAX_SUBMATCHES);
    Ok(Some(GrepMatch { path: normalize_path(&path), line, offset, text, submatches }))
}

pub const MAX_LINE_CHARS: usize = 2_000;

/// `around(text, at)` (2.4.3, #67017): a long line shows the part around its first match (at UTF-16 index `at`), not
/// its start, which may be far from the match. Cuts never split a character (#63967).
fn around(text: &str, at: usize) -> String {
    let length = js::utf16_len(text);
    let start = (at as i64 - (MAX_LINE_CHARS / 2) as i64).min(length as i64 - MAX_LINE_CHARS as i64).max(0) as usize;
    let rest = js::utf16_suffix(text, length - start);
    let more = js::utf16_len(rest) > MAX_LINE_CHARS;
    format!("{}{}{}", if start > 0 { "..." } else { "" }, js::utf16_prefix(rest, MAX_LINE_CHARS), if more { "..." } else { "" })
}

/// `preview(lines, match)`: rg reports a match's start as a byte offset into the line, which is also its index when
/// the line is ASCII. Data that is not valid UTF-8 comes as base64 `bytes`.
fn preview(data: &Value, start: usize) -> Option<String> {
    if let Some(text) = data.get("text").and_then(Value::as_str) {
        if js::utf16_len(text) <= MAX_LINE_CHARS {
            return Some(text.to_string());
        }
        // `TextEncoder.encodeInto(text, new Uint8Array(start)).read`: the code units of the whole characters that fit.
        let mut bytes = 0;
        let mut at = 0;
        for c in text.chars() {
            if bytes + c.len_utf8() > start {
                break;
            }
            bytes += c.len_utf8();
            at += c.len_utf16();
        }
        return Some(around(text, at));
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.get("bytes")?.as_str()?).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    if js::utf16_len(&text) <= MAX_LINE_CHARS {
        return Some(text.into_owned());
    }
    let at = js::utf16_len(&String::from_utf8_lossy(&bytes[..start.min(bytes.len())]));
    Some(around(&text, at))
}

/// `^(?:rg: )?error parsing glob `: rg's report of a filename glob it cannot parse. rg 13 omits the program name, and
/// ignore-file diagnostics start with a path and line number instead.
fn invalid_glob(stderr: &str) -> Option<String> {
    let rest = stderr.strip_prefix("rg: ").unwrap_or(stderr).strip_prefix("error parsing glob ")?;
    Some(rest.trim_end().to_string())
}

/// `RipgrepBinary.verify`: a download is only written and run when it matches the pinned hash
/// (release assets can be replaced after publication).
pub fn verify(bytes: &[u8], filename: &str, expected: &str) -> Result<(), String> {
    use sha2::Digest;
    let actual: String = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        return Err(format!("ripgrep download {filename} failed SHA-256 verification: expected {expected}, got {actual}"));
    }
    Ok(())
}

/// SHA-256 of each release asset, from the `<asset>.sha256` files published with ripgrep 16.0.0.
fn sha256(platform: &str) -> &'static str {
    match platform {
        "aarch64-apple-darwin" => "5a145656d5067144001bfce6648767fd3254599aa736f1ffdb7fb907760b8ca1",
        "aarch64-unknown-linux-gnu" => "0b0bddcfaf42be1f3c56bf929d70defd1a2d96f2577aecbd7029a3734ddb4740",
        "aarch64-unknown-linux-musl" => "374f1886be881e8e8683d7107278f7af1b6017fda75eb97de71f5783f42b0110",
        "x86_64-apple-darwin" => "aa9183b0e0bfac03c5818895ad18b75001c402d230063898abfe5a58cd413caa",
        "x86_64-unknown-linux-musl" => "54268ab4643c00a290a29b0086066d64b3f56236dd805ec64629a86f9bd29fd0",
        "aarch64-pc-windows-msvc" => "3302ede09745d33ca2b287bf3c6434c54cb35c3b408a7d3a265939961add5a1a",
        "i686-pc-windows-msvc" => "13516d80b8851949e5929b27accfa07b5df2228791f93f8422a6c7a25b7b2980",
        "x86_64-pc-windows-msvc" => "f418ae83e63046a94a7b5f3a44bf3a169f66e689164856ecee02547131c73931",
        _ => "",
    }
}

/// `PLATFORM[<arch>-<platform>[-musl]]`: ripgrep's glibc build can't run on musl, so musl arm64 machines, found by
/// their loader, take the musl one (2.4.5, #67392).
fn platform() -> Result<(&'static str, &'static str), String> {
    let musl = cfg!(target_os = "linux") && cfg!(target_arch = "aarch64") && Path::new("/lib/ld-musl-aarch64.so.1").exists();
    let key = format!(
        "{}-{}{}",
        match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            "x86" => "ia32",
            other => other,
        },
        match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        },
        if musl { "-musl" } else { "" }
    );
    Ok(match key.as_str() {
        "arm64-darwin" => ("aarch64-apple-darwin", "tar.gz"),
        "arm64-linux" => ("aarch64-unknown-linux-gnu", "tar.gz"),
        "arm64-linux-musl" => ("aarch64-unknown-linux-musl", "tar.gz"),
        "x64-darwin" => ("x86_64-apple-darwin", "tar.gz"),
        "x64-linux" => ("x86_64-unknown-linux-musl", "tar.gz"),
        "arm64-win32" => ("aarch64-pc-windows-msvc", "zip"),
        "ia32-win32" => ("i686-pc-windows-msvc", "zip"),
        "x64-win32" => ("x86_64-pc-windows-msvc", "zip"),
        _ => return Err(format!("unsupported platform for ripgrep: {key}")),
    })
}

#[cfg(unix)]
fn owned_by_other(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions.
    meta.uid() != unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn owned_by_other(_meta: &std::fs::Metadata) -> bool {
    false
}

fn set_mode(_path: &Path, _mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_path, std::fs::Permissions::from_mode(_mode)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `privateDirectory(directory, "rg")`: created 0700, never a symlink or another user's.
fn private_directory(directory: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory).map_err(|e| e.to_string())?;
    let info = std::fs::symlink_metadata(directory).map_err(|e| e.to_string())?;
    if !info.is_dir() || info.file_type().is_symlink() {
        return Err(format!("Unsafe rg directory: {}", directory.display()));
    }
    if owned_by_other(&info) {
        return Err(format!("rg directory is owned by another user: {}", directory.display()));
    }
    set_mode(directory, 0o700)
}

/// `write({directory, destination, name: "rg", bytes})`: a private temporary file renamed into place, so a reader
/// never sees a partial copy.
fn write_executable(target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let directory = target.parent().ok_or("ripgrep target has no directory")?;
    let temporary = directory.join(format!("rg.{}.{}.tmp", std::process::id(), oc_schema::id::create(false, None)));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o700);
        }
        let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        set_mode(&temporary, 0o755)?;
        std::fs::rename(&temporary, target).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

/// Ripgrep runner with a per-process cached binary path.
pub struct Ripgrep {
    bin: PathBuf,
    http: reqwest::Client,
    cached: Mutex<Option<PathBuf>>,
    /// Override the executable (tests / hosted environments).
    pub override_path: Option<PathBuf>,
}

impl Ripgrep {
    /// `bin` = `<cache>/bin`.
    pub fn new(bin: PathBuf, http: reqwest::Client) -> Self {
        Self { bin, http, cached: Mutex::new(None), override_path: None }
    }

    fn executable() -> &'static str {
        if cfg!(windows) { "rg.exe" } else { "rg" }
    }

    /// `<bin>/ripgrep/<version>/rg`: one folder per pinned version, so a new pin replaces the copy an older build
    /// downloaded (2.4.5, #66856).
    pub fn target(&self) -> PathBuf {
        self.bin.join("ripgrep").join(VERSION).join(Self::executable())
    }

    /// `existing`: an rg on PATH, then `OPENCODE_RIPGREP_PATH`, then an earlier download. ocd ships no rg of its own.
    fn existing(&self) -> Option<PathBuf> {
        if let Some(system) = crate::util::which(Self::executable(), None).filter(|p| p.is_file()) {
            return Some(system);
        }
        if let Some(shipped) = std::env::var_os("OPENCODE_RIPGREP_PATH").map(PathBuf::from).filter(|p| p.is_file()) {
            return Some(shipped);
        }
        Some(self.target()).filter(|p| p.is_file())
    }

    /// `RipgrepBinary.installed`: the rg [`Self::filepath`] finds without downloading one, if any.
    pub fn installed(&self) -> Option<PathBuf> {
        self.override_path.clone().or_else(|| self.existing())
    }

    /// `RipgrepBinary.filepath`.
    pub async fn filepath(&self) -> Result<PathBuf, String> {
        if let Some(path) = &self.override_path {
            return Ok(path.clone());
        }
        let mut cached = self.cached.lock().await;
        if let Some(path) = cached.as_ref() {
            return Ok(path.clone());
        }
        let path = match self.existing() {
            Some(found) => found,
            None => self.download(&self.target()).await?,
        };
        *cached = Some(path.clone());
        Ok(path)
    }

    async fn download(&self, target: &Path) -> Result<PathBuf, String> {
        let (platform, extension) = platform()?;
        let filename = format!("ripgrep-{VERSION}-{platform}.{extension}");
        let url = format!("https://github.com/BurntSushi/ripgrep/releases/download/{VERSION}/{filename}");
        let archive = self.bin.join(&filename);
        tracing::info!(url = %url, "downloading ripgrep");
        std::fs::create_dir_all(&self.bin).map_err(|e| e.to_string())?;
        let mut request = self.http.get(&url);
        for (k, v) in oc_util::trace::headers() {
            request = request.header(k, v);
        }
        let response = request.send().await.map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!("StatusCode: non 2xx status code ({} GET {url})", response.status().as_u16()));
        }
        let bytes = response.bytes().await.map_err(|e| e.to_string())?;
        if bytes.is_empty() {
            return Err(format!("failed to download ripgrep from {url}"));
        }
        verify(&bytes, &filename, sha256(platform))?;
        std::fs::write(&archive, &bytes).map_err(|e| e.to_string())?;
        let dir = self.bin.join(format!("ripgrep-{}", oc_schema::id::create(false, None)));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let result = self.extract(&archive, &dir, platform, extension, target).await;
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&archive);
        result.map(|_| target.to_path_buf())
    }

    async fn extract(&self, archive: &Path, dir: &Path, platform: &str, extension: &str, target: &Path) -> Result<(), String> {
        // Windows zips go through the bsdtar in System32 (Windows 10 1803+), not PowerShell, which policy can block.
        // Git's GNU tar can come first on PATH and cannot read zip, so the system copy is called by path. bsdtar
        // decodes its arguments in the ANSI code page, so it runs inside the temp dir and only sees the ASCII
        // archive name (126b7b633).
        let output = if extension == "zip" {
            let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            let tar = Path::new(&system_root).join("System32").join("tar.exe");
            let relative = archive
                .file_name()
                .map(|name| Path::new("..").join(name))
                .filter(|_| archive.parent() == dir.parent())
                .unwrap_or_else(|| archive.to_path_buf());
            tokio::process::Command::new(tar).arg("-xf").arg(relative).current_dir(dir).stdin(Stdio::null()).output().await
        } else {
            tokio::process::Command::new("tar")
                .arg("-xzf")
                .arg(archive)
                .arg("-C")
                .arg(dir)
                .current_dir(dir)
                .stdin(Stdio::null())
                .output()
                .await
        }
        .map_err(|e| e.to_string())?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("ripgrep extraction failed with code {}", output.status.code().unwrap_or(-1))
            });
        }
        let extracted = dir.join(format!("ripgrep-{VERSION}-{platform}")).join(if cfg!(windows) { "rg.exe" } else { "rg" });
        if !extracted.is_file() {
            return Err(format!("ripgrep archive did not contain executable: {}", extracted.to_string_lossy()));
        }
        private_directory(&self.bin.join("ripgrep"))?;
        let directory = target.parent().ok_or("ripgrep target has no directory")?;
        private_directory(directory)?;
        let bytes = std::fs::read(&extracted).map_err(|e| e.to_string())?;
        write_executable(target, &bytes)
    }

    async fn run<T>(
        &self,
        cwd: &Path,
        args: Vec<String>,
        limit: usize,
        pattern: Option<&str>,
        parse: impl Fn(&str) -> Result<Option<T>, RipgrepError>,
    ) -> Result<Vec<T>, RipgrepError> {
        let exe = self.filepath().await.map_err(RipgrepError::Failed)?;
        let mut child = tokio::process::Command::new(exe)
            .args(&args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| RipgrepError::Failed(format!("ripgrep execution failed: {e}")))?;
        let mut stderr = child.stderr.take().expect("stderr");
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buffer.len() < ERROR_BYTES {
                            let take = n.min(ERROR_BYTES - buffer.len());
                            buffer.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            String::from_utf8_lossy(&buffer).into_owned()
        });
        let stdout = child.stdout.take().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let mut rows = Vec::new();
        while let Some(line) = lines.next_line().await.map_err(|e| RipgrepError::Failed(e.to_string()))? {
            if line.is_empty() {
                continue;
            }
            if let Some(row) = parse(&line)? {
                rows.push(row);
                if rows.len() > limit {
                    let _ = child.start_kill();
                    rows.truncate(limit);
                    return Ok(rows);
                }
            }
        }
        let status = child.wait().await.map_err(|e| RipgrepError::Failed(e.to_string()))?;
        let code = status.code().unwrap_or(-1);
        let stderr = stderr_task.await.unwrap_or_default();
        if code == 2
            && let Some(message) = invalid_glob(&stderr)
        {
            return Err(RipgrepError::InvalidGlob(message));
        }
        if pattern.is_some() && code == 2 && is_invalid_pattern(&stderr) {
            return Err(RipgrepError::InvalidPattern(stderr.trim().to_string()));
        }
        if code != 0 && code != 1 && code != 2 {
            let trimmed = stderr.trim();
            return Err(RipgrepError::Failed(if trimmed.is_empty() { format!("ripgrep failed with code {code}") } else { trimmed.to_string() }));
        }
        Ok(if code == 1 { Vec::new() } else { rows })
    }

    /// File paths matching a glob (relative to `cwd`).
    pub async fn glob(&self, input: GlobInput<'_>) -> Result<Vec<String>, RipgrepError> {
        self.run(input.cwd, glob_args(input.pattern, input.hidden, input.follow), input.limit, None, |line| Ok(Some(normalize_path(line))))
            .await
            .map_err(|e| match e {
                RipgrepError::InvalidPattern(m) => RipgrepError::Failed(m),
                other => other,
            })
    }

    pub async fn find(&self, input: FindInput<'_>) -> Result<Vec<String>, RipgrepError> {
        self.run(input.cwd, find_args(input.pattern, input.exclude, input.hidden, input.follow), input.limit, None, |line| {
            Ok(Some(normalize_path(line)))
        })
        .await
    }

    pub async fn grep(&self, input: GrepInput<'_>) -> Result<Vec<GrepMatch>, RipgrepError> {
        self.run(input.cwd, grep_args(&input), input.limit, Some(input.pattern), parse_grep_line).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn args_exact() {
        assert_eq!(glob_args("**/*.ts", false, false), vec!["--no-config", "--files", "--glob=**/*.ts", "--glob=!**/.*", "--glob=!**/.git/**", "."]);
        assert_eq!(glob_args("*", true, true), vec!["--no-config", "--files", "--hidden", "--follow", "--glob=*", "--glob=!**/.git/**", "."]);
        let input = GrepInput { cwd: Path::new("."), pattern: "foo", file: Some("a.ts"), include: Some("*.ts"), literal: true, case_sensitive: Some(false), limit: 1 };
        assert_eq!(
            grep_args(&input),
            vec!["--no-config", "--json", "--hidden", "--no-messages", "--fixed-strings", "--ignore-case", "--glob=*.ts", "--glob=!**/.git/**", "--", "foo", "a.ts"]
        );
        assert_eq!(find_args("*", &["node_modules".into()], false, false), vec!["--no-config", "--files", "--glob=!node_modules", "--glob=!**/.git/**", "."]);
    }

    #[test]
    fn paths_and_json() {
        assert_eq!(normalize_path("././a/b"), "a/b");
        assert_eq!(normalize_path(".\\a\\b"), if cfg!(windows) { "a/b" } else { ".\\a\\b" });
        assert_eq!(normalize_path("\\actual\\name.txt"), if cfg!(windows) { "actual/name.txt" } else { "\\actual\\name.txt" });
        assert_eq!(normalize_path("//x"), "x");
        let line = r#"{"type":"match","data":{"path":{"text":"./src/a.ts"},"lines":{"text":"let x = 1\n"},"line_number":3,"absolute_offset":10,"submatches":[{"match":{"text":"x"},"start":4,"end":5}]}}"#;
        let m = parse_grep_line(line).unwrap().unwrap();
        assert_eq!(m.path, "src/a.ts");
        assert_eq!(m.text, "let x = 1\n");
        assert_eq!(m.line, 3);
        assert_eq!(m.submatches[0], Submatch { text: "x".into(), start: 4, end: 5 });
        assert!(parse_grep_line(r#"{"type":"begin","data":{}}"#).unwrap().is_none());
        assert!(parse_grep_line("nope").is_err());
    }

    fn matched(line: &str, pattern: &str) -> GrepMatch {
        let starts: Vec<usize> = line.match_indices(pattern).map(|(i, _)| i).collect();
        let record = json!({"type": "match", "data": {
            "path": {"text": "./a.txt"}, "lines": {"text": line}, "line_number": 1, "absolute_offset": 0,
            "submatches": starts.iter().map(|s| json!({"match": {"text": pattern}, "start": s, "end": s + pattern.len()})).collect::<Vec<_>>(),
        }});
        parse_grep_line(&record.to_string()).unwrap().unwrap()
    }

    /// ripgrep.test.ts "truncates oversized lines" and "cuts oversized line previews on whole characters" (2.4.3,
    /// #67017): a long line shows a window around its first match.
    #[test]
    fn previews_a_long_line_around_its_first_match() {
        let first = matched(&format!("Cloudflare{}\n", "x".repeat(70 * 1024)), "Cloudflare");
        assert_eq!(first.text, format!("Cloudflare{}...", "x".repeat(1_990)));
        let middle = matched(&format!("{0}Cloudflare{0}Cloudflare\n", "y".repeat(35 * 1024)), "Cloudflare");
        assert_eq!(middle.text, format!("...{}Cloudflare{}...", "y".repeat(1_000), "y".repeat(990)));
        let last = matched(&format!("{}Cloudflare\n", "z".repeat(35 * 1024)), "Cloudflare");
        assert_eq!(last.text, format!("...{}Cloudflare\n", "z".repeat(1_989)));
        let emoji = |line: String| matched(&line, "tail").text;
        assert_eq!(
            emoji(format!("{}😀{}tail{}\n", "x".repeat(1_999), "x".repeat(999), "x".repeat(2_000))),
            format!("...{}tail{}...", "x".repeat(999), "x".repeat(997))
        );
        assert_eq!(
            emoji(format!("{}tail{}😀{}\n", "x".repeat(2_000), "x".repeat(995), "x".repeat(2_000))),
            format!("...{}tail{}...", "x".repeat(1_000), "x".repeat(995))
        );
    }

    /// ripgrep.test.ts "greps lines that are not valid UTF-8" (2.3.1, #62249): rg's base64 `bytes` decode lossily.
    #[test]
    fn keeps_matches_that_are_not_valid_utf8() {
        use base64::Engine;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let line = format!(
            r#"{{"type":"match","data":{{"path":{{"bytes":"{}"}},"lines":{{"bytes":"{}"}},"line_number":1,"absolute_offset":0,"submatches":[{{"match":{{"text":"needle"}},"start":0,"end":6}},{{"match":{{"bytes":"{}"}},"start":7,"end":11}}]}}}}"#,
            b64(b"./lat\xe9.txt"),
            b64(b"needle caf\xe9\n"),
            b64(b"caf\xe9")
        );
        let m = parse_grep_line(&line).unwrap().unwrap();
        assert_eq!((m.path.as_str(), m.text.as_str()), ("lat\u{FFFD}.txt", "needle caf\u{FFFD}\n"));
        assert_eq!(m.submatches.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(), ["needle", "caf\u{FFFD}"]);
    }

    #[test]
    fn recognizes_invalid_glob_reports() {
        assert_eq!(invalid_glob("rg: error parsing glob '[': unclosed character class; missing ']'\n").as_deref(), Some("'[': unclosed character class; missing ']'"));
        assert_eq!(invalid_glob("error parsing glob '[': x").as_deref(), Some("'[': x"));
        assert_eq!(invalid_glob("./.ignore: line 1: error parsing glob '[z-a]': invalid range; 'z' > 'a'"), None);
    }

    // ripgrep.test.ts "RipgrepBinary.verify"
    #[test]
    fn verifies_downloads_against_the_pinned_hash() {
        use sha2::Digest;
        let bytes = b"ripgrep archive";
        let hash: String = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        assert!(verify(bytes, "ripgrep.tar.gz", &hash).is_ok());
        let error = verify(bytes, "ripgrep.tar.gz", &"0".repeat(64)).unwrap_err();
        assert!(error.starts_with("ripgrep download ripgrep.tar.gz failed SHA-256 verification"));
        assert_eq!(error, format!("ripgrep download ripgrep.tar.gz failed SHA-256 verification: expected {}, got {hash}", "0".repeat(64)));
    }

    // binary.ts (2.4.5, #66856): downloads live in `<bin>/ripgrep/<version>/`; an earlier download is reused, and
    // `installed` never downloads.
    #[test]
    fn downloads_go_in_a_folder_per_version() {
        let dir = tempfile::tempdir().unwrap();
        let ripgrep = Ripgrep::new(dir.path().join("bin"), reqwest::Client::new());
        let exe = if cfg!(windows) { "rg.exe" } else { "rg" };
        assert_eq!(ripgrep.target(), dir.path().join("bin").join("ripgrep").join("16.0.0").join(exe));
        if crate::util::which(exe, None).is_none() && std::env::var_os("OPENCODE_RIPGREP_PATH").is_none() {
            assert_eq!(ripgrep.installed(), None);
            std::fs::create_dir_all(ripgrep.target().parent().unwrap()).unwrap();
            std::fs::write(ripgrep.target(), "").unwrap();
            assert_eq!(ripgrep.installed(), Some(ripgrep.target()));
        }
        assert_eq!(sha256("aarch64-unknown-linux-musl"), "374f1886be881e8e8683d7107278f7af1b6017fda75eb97de71f5783f42b0110");
    }

    #[cfg(unix)]
    #[test]
    fn writes_the_executable_privately() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("ripgrep").join(VERSION).join("rg");
        private_directory(&dir.path().join("ripgrep")).unwrap();
        private_directory(target.parent().unwrap()).unwrap();
        write_executable(&target, b"#!/bin/sh\n").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"#!/bin/sh\n");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(target.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("ripgrep"), &link).unwrap();
        assert_eq!(private_directory(&link).unwrap_err(), format!("Unsafe rg directory: {}", link.display()));
    }

    #[tokio::test]
    async fn runs_system_ripgrep_when_available() {
        let Some(rg) = crate::util::which("rg", None) else { return };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\nworld\n").unwrap();
        std::fs::write(dir.path().join(".hidden"), "hello\n").unwrap();
        let mut ripgrep = Ripgrep::new(dir.path().join("bin"), reqwest::Client::new());
        ripgrep.override_path = Some(rg);
        let files = ripgrep.glob(GlobInput { cwd: dir.path(), pattern: "*", limit: 10, hidden: false, follow: false }).await.unwrap();
        assert_eq!(files, vec!["a.txt"]);
        let matches = ripgrep
            .grep(GrepInput { cwd: dir.path(), pattern: "hello", file: None, include: None, literal: false, case_sensitive: None, limit: 10 })
            .await
            .unwrap();
        assert_eq!(matches.len(), 2);
        let err = ripgrep
            .grep(GrepInput { cwd: dir.path(), pattern: "(", file: None, include: None, literal: false, case_sensitive: None, limit: 10 })
            .await
            .unwrap_err();
        assert!(matches!(err, RipgrepError::InvalidPattern(m) if m.contains("regex parse error")));
        let none = ripgrep
            .grep(GrepInput { cwd: dir.path(), pattern: "zzz", file: None, include: None, literal: false, case_sensitive: None, limit: 10 })
            .await
            .unwrap();
        assert!(none.is_empty());
        let one = ripgrep
            .grep(GrepInput { cwd: dir.path(), pattern: "hello", file: None, include: None, literal: false, case_sensitive: None, limit: 1 })
            .await
            .unwrap();
        assert_eq!(one.len(), 1);
        // ripgrep.test.ts / tool-search.test.ts (2.3.1, #63960): a malformed filename glob is its own error.
        let glob = ripgrep.glob(GlobInput { cwd: dir.path(), pattern: "[", limit: 10, hidden: false, follow: false }).await.unwrap_err();
        assert!(matches!(&glob, RipgrepError::InvalidGlob(m) if m.starts_with("'[': ")), "{glob:?}");
        let include = ripgrep
            .grep(GrepInput { cwd: dir.path(), pattern: "hello", file: None, include: Some("["), literal: false, case_sensitive: None, limit: 10 })
            .await
            .unwrap_err();
        assert_eq!(include, glob);
        // A malformed ignore file and a broken symlink still leave the matching files.
        #[cfg(unix)]
        {
            let tree = tempfile::tempdir().unwrap();
            std::fs::write(tree.path().join("visible.ts"), "needle\n").unwrap();
            std::fs::write(tree.path().join(".ignore"), "[z-a]\n").unwrap();
            std::os::unix::fs::symlink("missing", tree.path().join("broken")).unwrap();
            let files = ripgrep.glob(GlobInput { cwd: tree.path(), pattern: "*.ts", limit: 10, hidden: false, follow: true }).await.unwrap();
            assert_eq!(files, vec!["visible.ts"]);
            // ripgrep.test.ts (2.6.4, #70867): leading and embedded backslashes in a POSIX file name are kept.
            let names = tempfile::tempdir().unwrap();
            let file = "\\actual\\name.txt";
            std::fs::write(names.path().join(file), "needle\n").unwrap();
            let files = ripgrep.glob(GlobInput { cwd: names.path(), pattern: "*.txt", limit: 10, hidden: false, follow: false }).await.unwrap();
            assert_eq!(files, vec![file]);
            let entries = ripgrep
                .find(FindInput { cwd: names.path(), pattern: "*.txt", limit: 10, exclude: &[], hidden: false, follow: false })
                .await
                .unwrap();
            assert_eq!(entries, vec![file]);
            let matches = ripgrep
                .grep(GrepInput { cwd: names.path(), pattern: "needle", file: None, include: None, literal: false, case_sensitive: None, limit: 10 })
                .await
                .unwrap();
            assert_eq!(matches.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), vec![file]);
        }
    }
}
