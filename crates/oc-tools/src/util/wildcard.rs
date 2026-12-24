//! `core/src/util/wildcard.ts`.

/// `Wildcard.match(input, pattern)`.
pub fn matches(input: &str, pattern: &str) -> bool {
    let normalized = input.replace('\\', "/");
    compiled(pattern).is_some_and(|re| re.is_match(&normalized))
}

/// The most patterns [`compiled`] keeps; permission rules name few, so this is only a bound.
const CACHED: usize = 1024;

/// `pattern` as a regex, compiled once: every permission check matches each rule's patterns, and a tool listing
/// checks every tool against every rule. `None` when it doesn't compile.
fn compiled(pattern: &str) -> Option<regex::Regex> {
    static CACHE: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<String, Option<regex::Regex>>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some(re) = CACHE.lock().get(pattern) {
        return re.clone();
    }
    let re = compile(pattern);
    let mut cache = CACHE.lock();
    if cache.len() >= CACHED {
        cache.clear();
    }
    cache.insert(pattern.to_string(), re.clone());
    re
}

fn compile(pattern: &str) -> Option<regex::Regex> {
    let pattern = pattern.replace('\\', "/");
    let mut escaped = String::with_capacity(pattern.len() * 2);
    for c in pattern.chars() {
        match c {
            '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '*' => escaped.push_str(".*"),
            '?' => escaped.push('.'),
            _ => escaped.push_str(&regex::escape(&c.to_string())),
        }
    }
    if escaped.ends_with(" .*") {
        escaped.truncate(escaped.len() - 3);
        escaped.push_str("( .*)?");
    }
    let flags = if cfg!(windows) { "(?si)" } else { "(?s)" };
    regex::Regex::new(&format!("{flags}^{escaped}$")).ok()
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn basic() {
        assert!(matches("edit", "edit"));
        assert!(matches("anything", "*"));
        assert!(matches("git status", "git *"));
        assert!(matches("git", "git *"));
        assert!(!matches("gitx", "git *"));
        assert!(matches("a.b", "a.b"));
        assert!(!matches("axb", "a.b"));
        assert!(matches("abc", "a?c"));
        assert!(matches("opencode_session_rename", "opencode_*"));
        assert!(matches("line\nbreak", "line*"));
    }
}
