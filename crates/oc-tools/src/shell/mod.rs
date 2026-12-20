//! Shell support: selection, permission scanning, process service, result text.

pub mod daemon;
pub mod parse;
pub mod result;
pub mod scan;
pub mod select;
pub mod service;
#[cfg(all(test, unix))]
mod daemon_tests;

/// `NON_INTERACTIVE_ENV` (2.6.4, #72433): defaults for pipe-backed shell commands, so pagers, prompts, ANSI styling
/// and progress bars neither hang nor pollute the captured output. Set over the process's or session's environment
/// before the `shell.create.before` hooks, which may still change them. Interactive PTYs keep their own terminal
/// settings.
pub const NON_INTERACTIVE_ENV: [(&str, &str); 14] = [
    ("TERM", "dumb"),
    ("NO_COLOR", "1"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_EDITOR", "false"),
    ("GIT_SEQUENCE_EDITOR", "false"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("CARGO_TERM_PROGRESS_WHEN", "never"),
    ("PIP_NO_INPUT", "1"),
    ("PIP_PROGRESS_BAR", "off"),
    ("OPENCODE_TERMINAL", "1"),
];

/// Sets [`NON_INTERACTIVE_ENV`] over `env` (`{ ...baseEnv, ...NON_INTERACTIVE_ENV }`).
pub fn non_interactive(env: &mut std::collections::HashMap<String, String>) {
    for (key, value) in NON_INTERACTIVE_ENV {
        env.insert(key.to_string(), value.to_string());
    }
}
