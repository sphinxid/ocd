//! `tool/wait-guidance.ts` (2.6.4, `codemode_wait`): whether the `wait` tool is offered, and what a tool that just
//! started background work tells the model to do next.

/// `waitOffered`: `full_codemode` and the opt-in `codemode_wait` on, and `subagent_join` off (its join waits for owned
/// work instead).
pub fn offered(full_codemode: bool, codemode_wait: bool, subagent_join: bool) -> bool {
    full_codemode && codemode_wait && !subagent_join
}

/// `startedHint`: the last line of a background image's or video's start text.
pub fn started_hint(offered: bool) -> &'static str {
    if offered {
        "Keep working on other tasks, or call `wait` when you have nothing else to do."
    } else {
        "Work on other tasks, or briefly tell the user what you started and end your response."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offered_only_with_full_codemode_and_without_join() {
        assert!(offered(true, true, false));
        assert!(!offered(false, true, false));
        assert!(!offered(true, false, false));
        assert!(!offered(true, true, true));
        assert_eq!(started_hint(false), "Work on other tasks, or briefly tell the user what you started and end your response.");
        assert_eq!(started_hint(true), "Keep working on other tasks, or call `wait` when you have nothing else to do.");
    }
}
