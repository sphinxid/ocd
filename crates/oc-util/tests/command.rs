//! `oc_util::command` against the real `cmd.exe` (Windows only; the lookup rules are unit-tested everywhere). The
//! argument echo is this test binary re-run through a `.cmd` shim with `OC_UTIL_ARGS_OUT` set.

/// Writes the arguments after libtest's own five to `OC_UTIL_ARGS_OUT`.
#[test]
fn args_echo_entry() {
    let Some(out) = std::env::var_os("OC_UTIL_ARGS_OUT") else { return };
    let args: Vec<String> = std::env::args().skip(5).collect();
    std::fs::write(out, serde_json::to_string(&args).unwrap()).unwrap();
}

#[cfg(windows)]
mod windows {
    use oc_util::command::{LINE_BREAK_ERROR, command};

    fn no_env() -> [(&'static str, &'static str); 0] {
        []
    }

    /// The child's PATH: `dir` first, then this process's.
    fn path_with(dir: &std::path::Path) -> String {
        format!("{};{}", dir.display(), std::env::var("PATH").unwrap_or_default())
    }

    /// Upstream's "runs cmd scripts with spaces on Windows without shell".
    #[test]
    fn runs_cmd_scripts_with_spaces() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("with space");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("echo cmd.cmd");
        std::fs::write(&file, "@echo off\r\nif %~1==--stdio exit /b 0\r\nexit /b 7\r\n").unwrap();
        let status = command(&file.display().to_string(), &["--stdio"], None, no_env()).unwrap().status().unwrap();
        assert_eq!(status.code(), Some(0));
        let status = command(&file.display().to_string(), &["other"], None, no_env()).unwrap().status().unwrap();
        assert_eq!(status.code(), Some(7));
    }

    /// Upstream's "fails with a PlatformError for a line break sent to a cmd script on Windows".
    #[test]
    fn refuses_a_line_break_for_a_cmd_script() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("echo.cmd");
        std::fs::write(&file, "@echo off\r\necho %*\r\n").unwrap();
        let error = command(&file.display().to_string(), &["one\ntwo"], None, no_env()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), LINE_BREAK_ERROR);
    }

    /// A bare name runs its `.cmd` shim from PATH (the `npx` case), and every argument arrives unchanged.
    #[test]
    fn bare_name_runs_its_cmd_shim_with_arguments_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = std::env::current_exe().unwrap();
        std::fs::write(
            bin.join("echo-args.cmd"),
            format!("@\"{}\" args_echo_entry --exact --nocapture --test-threads=1 %*\r\n", exe.display()),
        )
        .unwrap();
        let out = tmp.path().join("args.json");
        // None may start with `-` (libtest would read it as an option); the rest are filters matching no test.
        let args = ["a b", "x&y|z", "100%", "%PATH%", "say \"hi\"", "^caret", "!bang!", "(p)<r>", "trail\\"];
        let env = [("PATH", path_with(&bin)), ("OC_UTIL_ARGS_OUT", out.display().to_string())];
        let status = command("echo-args", &args, Some(tmp.path()), env).unwrap().status().unwrap();
        assert!(status.success(), "{status}");
        let got: Vec<String> = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(got, args);
    }

    /// A missing bare name still fails to spawn with NotFound.
    #[test]
    fn missing_bare_name_is_not_found() {
        let error = command("oc-util-definitely-missing", &["x"], None, no_env()).unwrap().status().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
