//! Launching a configured command the way upstream's spawner does (`packages/util/src/cross-spawn-spawner.ts`, which
//! runs everything through cross-spawn 7.1.2).
//!
//! On Windows `CreateProcess` finds only `.exe` files, so a bare `npx` (really `npx.cmd`) fails. cross-spawn looks
//! the name up itself (`which` 2.0.2 and `isexe` 2.0.0 with win32 rules): the working directory first, then each
//! `PATH` folder, trying the child's `PATHEXT` extensions in order, then the bare name. An `.exe` or `.com` runs
//! directly; anything else it found runs through `cmd.exe /d /e:on /v:off /s /c "…"`, a `.bat` or `.cmd` by its
//! resolved path with its arguments in double quotes (`""` for a quote), any other file by the name as written with
//! `^`-escaped arguments. `%` becomes `%%cd:~,%` so `%VAR%` is never expanded, and a line break in the command or
//! an argument is refused, since `cmd.exe` would end the command there.
//!
//! The rules are pure functions of `PATH`, `PATHEXT` and a file check ([`plan_win32`]), tested on every platform;
//! [`command`] applies them on Windows only. Elsewhere it is `Command::new(program).args(args)`, unchanged.
//!
//! One difference: a name found nowhere is left to `CreateProcess` (so a missing command still fails to spawn with
//! `NotFound`) instead of being handed to `cmd.exe`, which would start and then exit 1 with "is not recognized".

use std::ffi::{OsStr, OsString};
use std::path::Path;

/// `which`'s `PATHEXT` when neither the child nor this process has one.
pub const DEFAULT_PATHEXT: &str = ".EXE;.CMD;.BAT;.COM";

/// cross-spawn's error for a line break that would reach `cmd.exe`.
pub const LINE_BREAK_ERROR: &str = "The command and its arguments cannot contain line breaks when executed through cmd.exe";

/// What the child would see, for the lookup.
#[derive(Debug, Clone, Copy)]
pub struct Win32Lookup<'a> {
    /// The child's `PATH` (this process's when the child's is unset or empty).
    pub path: Option<&'a str>,
    /// The child's `PATHEXT`, else this process's; [`DEFAULT_PATHEXT`] when neither is set or both are empty.
    pub pathext: Option<&'a str>,
    /// The absolute working directory the child starts in.
    pub cwd: &'a str,
    /// `%ComSpec%`, or `cmd.exe`.
    pub comspec: &'a str,
}

/// How to start a command on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Start `program` with `args`: an `.exe` or `.com` found on the search path, or a name found nowhere.
    Direct { program: String, args: Vec<String> },
    /// Start `comspec` with `line` as its verbatim command line.
    Shell { comspec: String, line: String },
}

/// `path.win32.isAbsolute`-ish: a drive with a separator, or a UNC path.
fn is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
        || (b.len() >= 2 && matches!(b[0], b'\\' | b'/') && matches!(b[1], b'\\' | b'/'))
}

/// `path.resolve(cwd, file)` for the paths `which` returns.
fn absolutize(file: &str, cwd: &str) -> String {
    if is_absolute(file) {
        return file.to_string();
    }
    if file.starts_with(['\\', '/']) {
        // Rooted on the working directory's drive.
        let drive = if cwd.as_bytes().get(1) == Some(&b':') { &cwd[..2] } else { "" };
        return format!("{drive}{file}");
    }
    let file = file.strip_prefix(".\\").or_else(|| file.strip_prefix("./")).unwrap_or(file);
    format!("{}\\{file}", cwd.trim_end_matches(['\\', '/']))
}

/// `path.win32.join(part, cmd)`, with `which`'s `./` prefix kept when the folder is empty.
fn join(part: &str, cmd: &str) -> String {
    let joined = if part.is_empty() { cmd.to_string() } else { format!("{}\\{cmd}", part.trim_end_matches(['\\', '/'])) };
    joined.replace('/', "\\")
}

/// `isexe`'s `checkPathExt`: any file passes when the list has an empty entry, else the name must end with one of
/// the extensions, ignoring case.
fn has_executable_extension(file: &str, pathext: &str) -> bool {
    let exts: Vec<&str> = pathext.split(';').collect();
    if exts.contains(&"") {
        return true;
    }
    let file = file.to_lowercase();
    exts.iter().any(|ext| file.ends_with(&ext.to_lowercase()))
}

/// `which.sync(cmd, { path, pathExt })` with win32 rules, as an absolute path.
fn which(cmd: &str, path: Option<&str>, pathext: &str, cwd: &str, is_file: &dyn Fn(&str) -> bool) -> Option<String> {
    // A name with a separator is only checked where it points; otherwise the working directory comes first.
    let folders: Vec<&str> =
        if cmd.contains(['/', '\\']) { vec![""] } else { std::iter::once(cwd).chain(path.unwrap_or("").split(';')).collect() };
    let mut exts: Vec<&str> = pathext.split(';').collect();
    // A name with a dot is tried as written first.
    if cmd.contains('.') && exts[0] != "" {
        exts.insert(0, "");
    }
    for folder in folders {
        let folder = folder.strip_prefix('"').and_then(|f| f.strip_suffix('"')).unwrap_or(folder);
        let base = join(folder, cmd);
        for ext in &exts {
            let candidate = absolutize(&format!("{base}{ext}"), cwd);
            if is_file(&candidate) && has_executable_extension(&candidate, pathext) {
                return Some(candidate);
            }
        }
    }
    None
}

/// cross-spawn's `resolveCommand`: the lookup with `PATHEXT`, then the exact name with none.
pub fn resolve_win32(cmd: &str, lookup: &Win32Lookup<'_>, is_file: &dyn Fn(&str) -> bool) -> Option<String> {
    let pathext = lookup.pathext.filter(|p| !p.is_empty()).unwrap_or(DEFAULT_PATHEXT);
    which(cmd, lookup.path, pathext, lookup.cwd, is_file).or_else(|| which(cmd, lookup.path, ";", lookup.cwd, is_file))
}

/// `shebang-command` 2.0.0: the interpreter named by a file's first line (`#!/usr/bin/env node` gives `node`,
/// `#!/bin/sh -e` gives `sh -e`).
pub fn shebang_command(head: &str) -> Option<String> {
    let rest = head.strip_prefix("#!")?;
    let line = rest.split(['\n', '\r', '\u{2028}', '\u{2029}']).next().unwrap_or("");
    let line = line.strip_prefix(' ').unwrap_or(line);
    let mut parts = line.split(' ');
    let path = parts.next().unwrap_or("");
    let argument = parts.next().filter(|a| !a.is_empty());
    let binary = path.rsplit('/').next().unwrap_or("");
    let command = if binary == "env" {
        argument.map(str::to_string)
    } else {
        Some(match argument {
            Some(argument) => format!("{binary} {argument}"),
            None => binary.to_string(),
        })
    };
    command.filter(|c| !c.is_empty())
}

fn assert_no_line_breaks(arg: &str) -> Result<(), String> {
    if arg.contains(['\r', '\n']) { Err(LINE_BREAK_ERROR.to_string()) } else { Ok(()) }
}

/// `%VAR%` expands even inside quotes or after `^`; `%cd:~,%` is an empty piece of `%cd%` that breaks it up.
fn escape_percent(arg: &str) -> String {
    arg.replace('%', "%%cd:~,%")
}

/// Quotes `arg` for the Microsoft C runtime rules: backslashes double only before a quote or the end.
fn quote_argument(arg: &str, escaped_quote: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == '"' {
            quoted.push_str(&"\\".repeat(backslashes * 2));
            quoted.push_str(escaped_quote);
        } else {
            quoted.push_str(&"\\".repeat(backslashes));
            quoted.push(c);
        }
        backslashes = 0;
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// cross-spawn's `escape.command`: the name in quotes, so `cmd.exe` reads it as one.
pub fn escape_command(arg: &str) -> Result<String, String> {
    assert_no_line_breaks(arg)?;
    Ok(format!("\"{}\"", escape_percent(arg)))
}

/// cross-spawn's `escape.argument`: quoted, then every `cmd.exe` metacharacter escaped with `^`.
pub fn escape_argument(arg: &str) -> Result<String, String> {
    assert_no_line_breaks(arg)?;
    let quoted = quote_argument(arg, "\\\"");
    let mut escaped = String::with_capacity(quoted.len() * 2);
    for c in quoted.chars() {
        if matches!(c, '(' | ')' | ']' | '[' | '!' | '^' | '"' | '`' | '<' | '>' | '&' | '|' | ';' | ',' | ' ' | '*' | '?') {
            escaped.push('^');
        }
        escaped.push(c);
    }
    Ok(escape_percent(&escaped))
}

/// cross-spawn's `escape.batchCommand`.
pub fn escape_batch_command(arg: &str) -> Result<String, String> {
    escape_command(arg)
}

/// cross-spawn's `escape.batchArgument`: a batch file reads `%*` or `"%~1"` a second time, after `^` escapes are
/// gone, so the argument is only quoted (`""` for a quote), which keeps metacharacters literal in both readings.
pub fn escape_batch_argument(arg: &str) -> Result<String, String> {
    assert_no_line_breaks(arg)?;
    Ok(escape_percent(&quote_argument(arg, "\"\"")))
}

fn is_executable(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.ends_with(".com") || lower.ends_with(".exe")
}

/// Windows drops trailing dots and spaces from file names, so `foo.bat ` is a batch file.
fn is_batch(file: &str) -> bool {
    let lower = file.trim_end_matches(|c: char| c == '.' || c.is_whitespace()).to_ascii_lowercase();
    lower.ends_with(".bat") || lower.ends_with(".cmd")
}

/// cross-spawn's `parseNonShell` on Windows: how to start `command` with `args`. `is_file` checks an absolute path;
/// `head` reads the first 150 bytes of a file found, for a shebang. An `Err` is [`LINE_BREAK_ERROR`].
pub fn plan_win32(
    command: &str,
    args: &[String],
    lookup: &Win32Lookup<'_>,
    is_file: &dyn Fn(&str) -> bool,
    head: &dyn Fn(&str) -> Option<String>,
) -> Result<Launch, String> {
    // File names can't hold quotes and cmd.exe ignores them in names.
    let mut command = command.replace('"', "");
    let mut args = args.to_vec();
    let mut file = resolve_win32(&command, lookup, is_file);
    if let Some(found) = file.clone()
        && let Some(interpreter) = head(&found).and_then(|h| shebang_command(&h))
    {
        args.insert(0, found);
        command = interpreter;
        file = resolve_win32(&command, lookup, is_file);
    }
    let Some(file) = file else {
        return Ok(Launch::Direct { program: command, args });
    };
    if is_executable(&file) {
        return Ok(Launch::Direct { program: file, args });
    }
    let mut parts = Vec::with_capacity(args.len() + 1);
    if is_batch(&file) {
        // By its resolved path: run through a quoted name found on PATH, cmd.exe would set `%~dp0` to the working
        // directory.
        parts.push(escape_batch_command(&file)?);
        for arg in &args {
            parts.push(escape_batch_argument(arg)?);
        }
    } else {
        parts.push(escape_command(&command.replace('/', "\\"))?);
        for arg in &args {
            parts.push(escape_argument(arg)?);
        }
    }
    // /e:on for the `%cd:~,%` trick, /v:off so `!VAR!` stays literal, whatever the registry says.
    Ok(Launch::Shell { comspec: lookup.comspec.to_string(), line: format!("/d /e:on /v:off /s /c \"{}\"", parts.join(" ")) })
}

/// A `Command` that starts `program` with `args` in `cwd` (this process's when `None`) with `env` on top of this
/// process's environment, as upstream's spawner would. On Windows the program is looked up through `PATH` and
/// `PATHEXT` ([`plan_win32`]); a line break bound for `cmd.exe` is an `InvalidInput` error.
pub fn command<S, K, V>(
    program: &str,
    args: &[S],
    cwd: Option<&Path>,
    env: impl IntoIterator<Item = (K, V)>,
) -> std::io::Result<std::process::Command>
where
    S: AsRef<str>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let env: Vec<(OsString, OsString)> = env.into_iter().map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned())).collect();
    let args: Vec<String> = args.iter().map(|a| a.as_ref().to_string()).collect();
    let mut command = launch(program, args, cwd, &env)?;
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.envs(env);
    Ok(command)
}

#[cfg(not(windows))]
fn launch(program: &str, args: Vec<String>, _cwd: Option<&Path>, _env: &[(OsString, OsString)]) -> std::io::Result<std::process::Command> {
    let mut command = std::process::Command::new(program);
    command.args(args);
    Ok(command)
}

#[cfg(windows)]
fn launch(program: &str, args: Vec<String>, cwd: Option<&Path>, env: &[(OsString, OsString)]) -> std::io::Result<std::process::Command> {
    use std::os::windows::process::CommandExt;
    let child = |name: &str| {
        env.iter()
            .rev()
            .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.to_string_lossy().into_owned())
            .filter(|v| !v.is_empty())
    };
    let host = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()).filter(|v| !v.is_empty());
    let path = child("PATH").or_else(|| host("PATH"));
    let pathext = child("PATHEXT").or_else(|| host("PATHEXT"));
    let comspec = host("ComSpec").unwrap_or_else(|| "cmd.exe".to_string());
    let base = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let cwd = std::path::absolute(&base).unwrap_or(base).to_string_lossy().into_owned();
    let lookup = Win32Lookup { path: path.as_deref(), pathext: pathext.as_deref(), cwd: &cwd, comspec: &comspec };
    let is_file = |file: &str| std::fs::metadata(file).is_ok_and(|m| m.is_file());
    let head = |file: &str| {
        use std::io::Read;
        let mut buf = [0u8; 150];
        let n = std::fs::File::open(file).and_then(|mut f| f.read(&mut buf)).ok()?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    };
    match plan_win32(program, &args, &lookup, &is_file, &head) {
        Ok(Launch::Direct { program, args }) => {
            let mut command = std::process::Command::new(program);
            command.args(args);
            Ok(command)
        }
        Ok(Launch::Shell { comspec, line }) => {
            let mut command = std::process::Command::new(comspec);
            command.raw_arg(line);
            Ok(command)
        }
        Err(message) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn lookup<'a>(path: &'a str, pathext: Option<&'a str>) -> Win32Lookup<'a> {
        Win32Lookup { path: Some(path), pathext, cwd: "C:\\work", comspec: "C:\\Windows\\system32\\cmd.exe" }
    }

    fn files(list: &[&str]) -> impl Fn(&str) -> bool {
        // Windows file names ignore case.
        let set: HashSet<String> = list.iter().map(|f| f.to_lowercase()).collect();
        move |f: &str| set.contains(&f.to_lowercase())
    }

    fn no_head(_: &str) -> Option<String> {
        None
    }

    fn plan(command: &str, args: &[&str], lookup: &Win32Lookup<'_>, is_file: &dyn Fn(&str) -> bool) -> Result<Launch, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        plan_win32(command, &args, lookup, is_file, &no_head)
    }

    fn shell(line: &str) -> Launch {
        Launch::Shell { comspec: "C:\\Windows\\system32\\cmd.exe".into(), line: line.into() }
    }

    #[test]
    fn bare_names_take_the_first_pathext_match_in_order() {
        let path = "C:\\bin;C:\\nodejs";
        // npm installs `npx` (a shell script), `npx.cmd` and `npx.ps1` side by side.
        let is_file = files(&["C:\\nodejs\\npx", "C:\\nodejs\\npx.cmd", "C:\\nodejs\\npx.ps1"]);
        let found = resolve_win32("npx", &lookup(path, Some(".COM;.EXE;.BAT;.CMD;.VBS;.JS;.PS1")), &is_file);
        // The extension is spelled as PATHEXT spells it.
        assert_eq!(found.as_deref(), Some("C:\\nodejs\\npx.CMD"));
        // In one folder the extension earlier in PATHEXT wins.
        let is_file = files(&["C:\\nodejs\\npx.cmd", "C:\\nodejs\\npx.ps1"]);
        assert_eq!(resolve_win32("npx", &lookup(path, Some(".PS1;.CMD")), &is_file).as_deref(), Some("C:\\nodejs\\npx.PS1"));
        assert_eq!(resolve_win32("npx", &lookup(path, Some(".CMD;.PS1")), &is_file).as_deref(), Some("C:\\nodejs\\npx.CMD"));
        // An earlier folder wins over an extension earlier in PATHEXT.
        let is_file = files(&["C:\\nodejs\\npx.cmd", "C:\\bin\\npx.ps1"]);
        assert_eq!(resolve_win32("npx", &lookup(path, Some(".CMD;.PS1")), &is_file).as_deref(), Some("C:\\bin\\npx.PS1"));
    }

    #[test]
    fn default_pathext_and_the_working_directory_first() {
        let is_file = files(&["C:\\work\\tool.bat", "C:\\bin\\tool.exe", "C:\\bin\\other.com"]);
        // Without PATHEXT: .EXE;.CMD;.BAT;.COM. The working directory is searched before PATH.
        assert_eq!(resolve_win32("tool", &lookup("C:\\bin", None), &is_file).as_deref(), Some("C:\\work\\tool.BAT"));
        assert_eq!(resolve_win32("tool", &lookup("C:\\bin", Some("")), &is_file).as_deref(), Some("C:\\work\\tool.BAT"));
        assert_eq!(resolve_win32("other", &lookup("C:\\bin", None), &is_file).as_deref(), Some("C:\\bin\\other.COM"));
        assert_eq!(resolve_win32("missing", &lookup("C:\\bin", None), &is_file), None);
    }

    #[test]
    fn explicit_extensions_and_files_without_one() {
        let is_file = files(&["C:\\bin\\npx.cmd", "C:\\bin\\notes.txt", "C:\\bin\\script", "C:\\bin\\v1.2.exe"]);
        let l = lookup("C:\\bin", Some(".EXE;.CMD"));
        // A name with a dot is tried as written first, and passes when it ends with a PATHEXT extension.
        assert_eq!(resolve_win32("npx.cmd", &l, &is_file).as_deref(), Some("C:\\bin\\npx.cmd"));
        assert_eq!(resolve_win32("NPX.CMD", &l, &is_file).as_deref(), Some("C:\\bin\\NPX.CMD"));
        // A dot that isn't an extension: `v1.2` then `v1.2.EXE`.
        assert_eq!(resolve_win32("v1.2", &l, &is_file).as_deref(), Some("C:\\bin\\v1.2.EXE"));
        // No PATHEXT match: the second lookup takes any file with that exact name.
        assert_eq!(resolve_win32("notes.txt", &l, &is_file).as_deref(), Some("C:\\bin\\notes.txt"));
        assert_eq!(resolve_win32("script", &l, &is_file).as_deref(), Some("C:\\bin\\script"));
        // An empty PATHEXT entry lets any file pass in the first lookup, still in PATHEXT order.
        let is_file = files(&["C:\\bin\\x", "C:\\bin\\x.cmd"]);
        assert_eq!(resolve_win32("x", &lookup("C:\\bin", Some(".EXE;;.CMD")), &is_file).as_deref(), Some("C:\\bin\\x"));
        assert_eq!(resolve_win32("x", &lookup("C:\\bin", Some(".EXE;.CMD;")), &is_file).as_deref(), Some("C:\\bin\\x.CMD"));
        // Folders are not files.
        assert_eq!(resolve_win32("dir", &l, &files(&[])), None);
    }

    #[test]
    fn paths_with_separators_skip_the_search() {
        let is_file = files(&[
            "C:\\work\\vendor\\bin\\pint",
            "C:\\work\\vendor\\bin\\pint.bat",
            "C:\\bin\\vendor\\bin\\other.exe",
            "D:\\tools\\fmt.cmd",
            "C:\\abs\\fmt.exe",
        ]);
        let l = lookup("C:\\bin", Some(".COM;.EXE;.BAT;.CMD"));
        // Relative to the working directory, forward slashes and all; composer's `pint.bat` beside `pint`.
        assert_eq!(resolve_win32("./vendor/bin/pint", &l, &is_file).as_deref(), Some("C:\\work\\vendor\\bin\\pint.BAT"));
        assert_eq!(resolve_win32("vendor\\bin\\pint", &l, &is_file).as_deref(), Some("C:\\work\\vendor\\bin\\pint.BAT"));
        // Never searched for on PATH.
        assert_eq!(resolve_win32("vendor/bin/other", &l, &is_file), None);
        assert_eq!(resolve_win32("D:/tools/fmt", &l, &is_file).as_deref(), Some("D:\\tools\\fmt.CMD"));
        assert_eq!(resolve_win32("\\abs\\fmt", &l, &is_file).as_deref(), Some("C:\\abs\\fmt.EXE"));
    }

    #[test]
    fn path_folders_quoted_relative_or_empty() {
        let is_file = files(&["C:\\Program Files\\nodejs\\npx.cmd", "C:\\work\\tools\\fmt.cmd"]);
        let l = lookup("\"C:\\Program Files\\nodejs\";C:\\none\\", Some(".CMD"));
        assert_eq!(resolve_win32("npx", &l, &is_file).as_deref(), Some("C:\\Program Files\\nodejs\\npx.CMD"));
        // A relative folder is relative to the working directory.
        assert_eq!(resolve_win32("fmt", &lookup(";tools", Some(".CMD")), &is_file).as_deref(), Some("C:\\work\\tools\\fmt.CMD"));
    }

    #[test]
    fn executables_run_directly() {
        let is_file = files(&["C:\\bin\\rg.exe", "C:\\bin\\old.COM"]);
        let l = lookup("C:\\bin", None);
        assert_eq!(
            plan("rg", &["a b", "x\"y"], &l, &is_file),
            Ok(Launch::Direct { program: "C:\\bin\\rg.EXE".into(), args: vec!["a b".into(), "x\"y".into()] })
        );
        assert_eq!(plan("old", &[], &l, &is_file), Ok(Launch::Direct { program: "C:\\bin\\old.COM".into(), args: vec![] }));
        // Found nowhere: left to CreateProcess as written (minus quotes), so it still fails with NotFound.
        assert_eq!(
            plan("\"missing\"", &["x"], &l, &is_file),
            Ok(Launch::Direct { program: "missing".into(), args: vec!["x".into()] })
        );
        assert_eq!(
            plan("/definitely/not/here", &[], &l, &is_file),
            Ok(Launch::Direct { program: "/definitely/not/here".into(), args: vec![] })
        );
    }

    #[test]
    fn batch_files_run_through_cmd_by_their_resolved_path() {
        let is_file = files(&["C:\\Program Files\\nodejs\\npx.cmd", "C:\\x%y\\run.bat"]);
        let l = lookup("C:\\Program Files\\nodejs;C:\\x%y", Some(".EXE;.CMD;.BAT"));
        assert_eq!(
            plan("npx", &["-y", "@modelcontextprotocol/server-everything"], &l, &is_file),
            Ok(shell("/d /e:on /v:off /s /c \"\"C:\\Program Files\\nodejs\\npx.CMD\" \"-y\" \"@modelcontextprotocol/server-everything\"\""))
        );
        // Quotes in the name are dropped before the lookup.
        assert_eq!(plan("\"npx\"", &[], &l, &is_file), Ok(shell("/d /e:on /v:off /s /c \"\"C:\\Program Files\\nodejs\\npx.CMD\"\"")));
        // Metacharacters stay literal inside double quotes; a quote doubles; % never expands.
        assert_eq!(
            plan("run", &["a&b|c", "say \"hi\"", "%PATH%", "", "trail\\", "^!x!"], &l, &is_file),
            Ok(shell(
                "/d /e:on /v:off /s /c \"\"C:\\x%%cd:~,%y\\run.BAT\" \"a&b|c\" \"say \"\"hi\"\"\" \"%%cd:~,%PATH%%cd:~,%\" \"\" \"trail\\\\\" \"^!x!\"\""
            ))
        );
    }

    #[test]
    fn trailing_dots_and_spaces_still_mean_a_batch_file() {
        assert!(is_batch("C:\\a\\x.cmd. "));
        assert!(is_batch("C:\\a\\x.BAT\t"));
        assert!(!is_batch("C:\\a\\x.cmdx"));
        // `run.cmd.` is found by the exact-name lookup (Windows drops the dot) and run as a batch file.
        let is_file = files(&["C:\\bin\\run.cmd."]);
        assert_eq!(
            plan("run.cmd.", &["a"], &lookup("C:\\bin", Some(".EXE;.CMD")), &is_file),
            Ok(shell("/d /e:on /v:off /s /c \"\"C:\\bin\\run.cmd.\" \"a\"\""))
        );
    }

    #[test]
    fn other_files_run_through_cmd_by_name_with_caret_escapes() {
        let is_file = files(&["C:\\bin\\fmt.ps1", "C:\\work\\tools\\go"]);
        let l = lookup("C:\\bin", Some(".EXE;.PS1"));
        assert_eq!(
            plan("fmt", &["a b", "x&y", "100%"], &l, &is_file),
            Ok(shell("/d /e:on /v:off /s /c \"\"fmt\" ^\"a^ b^\" ^\"x^&y^\" ^\"100%%cd:~,%^\"\""))
        );
        // The name as written, with forward slashes turned around.
        assert_eq!(plan("tools/go", &[], &l, &is_file), Ok(shell("/d /e:on /v:off /s /c \"\"tools\\go\"\"")));
    }

    #[test]
    fn line_breaks_never_reach_cmd() {
        let is_file = files(&["C:\\bin\\echo.cmd", "C:\\bin\\fmt.ps1", "C:\\bin\\rg.exe"]);
        let l = lookup("C:\\bin", Some(".EXE;.CMD;.PS1"));
        assert_eq!(plan("echo", &["one\ntwo"], &l, &is_file), Err(LINE_BREAK_ERROR.to_string()));
        assert_eq!(plan("echo", &["one\rtwo"], &l, &is_file), Err(LINE_BREAK_ERROR.to_string()));
        assert_eq!(plan("fmt", &["a\nb"], &l, &is_file), Err(LINE_BREAK_ERROR.to_string()));
        // An executable gets its arguments without cmd.exe.
        assert!(matches!(plan("rg", &["a\nb"], &l, &is_file), Ok(Launch::Direct { .. })));
    }

    #[test]
    fn shebang_scripts_run_their_interpreter() {
        let is_file = files(&["C:\\bin\\tool", "C:\\node\\node.exe", "C:\\bin\\sh-tool"]);
        let l = lookup("C:\\bin;C:\\node", Some(".EXE"));
        let head = |f: &str| match f {
            "C:\\bin\\tool" => Some("#!/usr/bin/env node\nconsole.log(1)\n".to_string()),
            "C:\\bin\\sh-tool" => Some("#!/bin/sh -e\n".to_string()),
            _ => None,
        };
        assert_eq!(
            plan_win32("tool", &["x".into()], &l, &is_file, &head),
            Ok(Launch::Direct { program: "C:\\node\\node.EXE".into(), args: vec!["C:\\bin\\tool".into(), "x".into()] })
        );
        // An interpreter found nowhere is left to CreateProcess with the script as its first argument.
        assert_eq!(
            plan_win32("sh-tool", &[], &l, &is_file, &head),
            Ok(Launch::Direct { program: "sh -e".into(), args: vec!["C:\\bin\\sh-tool".into()] })
        );
    }

    #[test]
    fn shebang_command_matches_the_package() {
        // Golden values from shebang-command 2.0.0.
        assert_eq!(shebang_command("#!/usr/bin/env node\nx").as_deref(), Some("node"));
        assert_eq!(shebang_command("#!/usr/bin/env node\r\n").as_deref(), Some("node"));
        assert_eq!(shebang_command("#!/bin/sh\n").as_deref(), Some("sh"));
        assert_eq!(shebang_command("#! /usr/bin/python3 -u\n").as_deref(), Some("python3 -u"));
        assert_eq!(shebang_command("#!node").as_deref(), Some("node"));
        assert_eq!(shebang_command("#!/usr/bin/env\n"), None);
        assert_eq!(shebang_command("no"), None);
        assert_eq!(shebang_command("@echo off\r\n"), None);
    }

    #[test]
    fn escapes_match_cross_spawn() {
        // Golden values from cross-spawn 7.1.2's lib/util/escape.js: (input, argument, batchArgument).
        let cases: &[(&str, &str, &str)] = &[
            ("simple", "^\"simple^\"", "\"simple\""),
            ("", "^\"^\"", "\"\""),
            ("a b", "^\"a^ b^\"", "\"a b\""),
            ("a\"b", "^\"a\\^\"b^\"", "\"a\"\"b\""),
            ("a\\\"b", "^\"a\\\\\\^\"b^\"", "\"a\\\\\"\"b\""),
            ("trail\\", "^\"trail\\\\^\"", "\"trail\\\\\""),
            ("trail\\\\", "^\"trail\\\\\\\\^\"", "\"trail\\\\\\\\\""),
            ("C:\\path\\", "^\"C:\\path\\\\^\"", "\"C:\\path\\\\\""),
            ("%PATH%", "^\"%%cd:~,%PATH%%cd:~,%^\"", "\"%%cd:~,%PATH%%cd:~,%\""),
            ("a&b|c", "^\"a^&b^|c^\"", "\"a&b|c\""),
            ("^caret", "^\"^^caret^\"", "\"^caret\""),
            ("!bang!", "^\"^!bang^!^\"", "\"!bang!\""),
            ("(x)[y]", "^\"^(x^)^[y^]^\"", "\"(x)[y]\""),
            ("`t` <r> ;,*?", "^\"^`t^`^ ^<r^>^ ^;^,^*^?^\"", "\"`t` <r> ;,*?\""),
            ("q\\\\\"q", "^\"q\\\\\\\\\\^\"q^\"", "\"q\\\\\\\\\"\"q\""),
            ("π ünï", "^\"π^ ünï^\"", "\"π ünï\""),
            ("100%", "^\"100%%cd:~,%^\"", "\"100%%cd:~,%\""),
            ("\"quoted\"", "^\"\\^\"quoted\\^\"^\"", "\"\"\"quoted\"\"\""),
        ];
        for (input, argument, batch) in cases {
            assert_eq!(escape_argument(input).as_deref(), Ok(*argument), "argument {input:?}");
            assert_eq!(escape_batch_argument(input).as_deref(), Ok(*batch), "batchArgument {input:?}");
        }
        assert_eq!(escape_command("npx").as_deref(), Ok("\"npx\""));
        assert_eq!(escape_command("foo bar").as_deref(), Ok("\"foo bar\""));
        assert_eq!(escape_batch_command("C:\\a b\\x%y.cmd").as_deref(), Ok("\"C:\\a b\\x%%cd:~,%y.cmd\""));
        for f in [escape_command, escape_argument, escape_batch_command, escape_batch_argument] {
            assert_eq!(f("a\nb"), Err(LINE_BREAK_ERROR.to_string()));
        }
    }

    #[test]
    fn command_keeps_the_program_as_written_off_windows() {
        if cfg!(windows) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let command = command("npx", &["-y", "a\nb"], Some(dir.path()), [("PATHEXT", ".CMD")]).unwrap();
        assert_eq!(command.get_program(), "npx");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["-y", "a\nb"]);
        assert_eq!(command.get_current_dir(), Some(dir.path()));
        assert_eq!(command.get_envs().collect::<Vec<_>>(), [(OsStr::new("PATHEXT"), Some(OsStr::new(".CMD")))]);
    }
}
