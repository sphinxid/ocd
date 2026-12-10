//! The whole-action checks of `Permission.Policy` (2.4.3 `core/src/permission/policy.ts`, #65899, #65907, #65945)
//! over one flat, last-match-wins ruleset (`PermissionPolicy.fromRules`), the only policy callers outside the
//! permission service build.

use std::collections::BTreeSet;

use oc_schema::types::{Effect, PermissionRule};

use crate::util::wildcard;

/// `isUniversalPattern`: true when `pattern` matches every string: one or more `*`, optionally followed by ` *`
/// (which compiles to `( .*)?`).
pub fn is_universal_pattern(pattern: &str) -> bool {
    let stars = pattern.trim_start_matches('*');
    stars.len() < pattern.len() && (stars.is_empty() || stars == " *")
}

/// `explicitActions` (2.4.6, #66227): actions only an allow rule naming them grants, such as one saved by "Allow
/// always". A blanket allow, like `"permission": "allow"`, asks for them instead; a deny or ask by any pattern still
/// applies.
pub const EXPLICIT_ACTIONS: [&str; 1] = ["artifact_publish"];

/// `matchesAction`: whether `rule` applies to `action`. An allow whose action is a pattern other than the action itself
/// never grants an explicit action.
pub fn matches_action(rule: &PermissionRule, action: &str) -> bool {
    if rule.effect == Effect::Allow && rule.action != action && EXPLICIT_ACTIONS.contains(&action) {
        return false;
    }
    wildcard::matches(action, &rule.action)
}

fn rank(effect: Effect) -> u8 {
    match effect {
        Effect::Allow => 0,
        Effect::Ask => 1,
        Effect::Deny => 2,
    }
}

/// `reachableEffects(fromRules(rules), action)`: every effect `evaluate(action, r)` can return for some resource `r`
/// (a sound over-approximation). A universal rule replaces what earlier rules made reachable.
pub fn reachable_effects(rules: &[PermissionRule], action: &str) -> Vec<Effect> {
    let mut reachable = BTreeSet::from([rank(Effect::Ask)]);
    for rule in rules.iter().filter(|rule| matches_action(rule, action)) {
        if is_universal_pattern(&rule.resource) {
            reachable.clear();
        }
        reachable.insert(rank(rule.effect));
    }
    reachable
        .into_iter()
        .map(|r| match r {
            0 => Effect::Allow,
            1 => Effect::Ask,
            _ => Effect::Deny,
        })
        .collect()
}

/// `isActionDenied`: true only when every resource of `action` is denied. Narrow denies after a blanket deny keep it
/// denied, and narrow denies alone never deny an otherwise reachable action.
pub fn is_action_denied(action: &str, rules: &[PermissionRule]) -> bool {
    reachable_effects(rules, action) == [Effect::Deny]
}

/// `hasDeny`: whether any resource of `action` can be denied (overridden denies don't count).
pub fn has_deny(action: &str, rules: &[PermissionRule]) -> bool {
    reachable_effects(rules, action).contains(&Effect::Deny)
}

/// `scopedRules(fromRules(rules), action)`: the live rules for `action` that name specific resources, in order; a later
/// universal rule drops those before it.
pub fn scoped_rules(rules: &[PermissionRule], action: &str) -> Vec<PermissionRule> {
    let mut out = Vec::new();
    for rule in rules.iter().filter(|rule| matches_action(rule, action)) {
        if is_universal_pattern(&rule.resource) {
            out.clear();
        } else {
            out.push(rule.clone());
        }
    }
    out
}

/// `Permission.site(url)` (2.4.3, #66000): what "Allow always" saves for a web URL: its site, as written, with and
/// without a path, so approving one page doesn't allow every URL. The site ends where URL parsing ends it, including at
/// `\\`. A URL with credentials or whitespace in its site saves only itself; a site or URL with `*` or `?` (wildcards
/// in rules) saves nothing.
pub fn site(url: &str) -> Vec<String> {
    let scheme = ["https://", "http://"].into_iter().find(|s| url.get(..s.len()).is_some_and(|p| p.eq_ignore_ascii_case(s)));
    if let Some(scheme) = scheme {
        let rest = &url[scheme.len()..];
        let end = rest
            .find(|c: char| matches!(c, '/' | '\\' | '?' | '#' | '@' | '*') || c.is_whitespace() || c == '\u{feff}')
            .unwrap_or(rest.len());
        let next = rest[end..].chars().next();
        if end > 0 && next.is_none_or(|c| matches!(c, '/' | '\\' | '?' | '#')) {
            let origin = &url[..scheme.len() + end];
            return vec![origin.to_string(), format!("{origin}/*")];
        }
    }
    if url.contains(['*', '?']) {
        return vec![];
    }
    vec![url.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(action: &str, resource: &str, effect: Effect) -> PermissionRule {
        PermissionRule { action: action.into(), resource: resource.into(), effect }
    }

    // permission.test.ts "Permission.isActionDenied" (2.4.3).
    #[test]
    fn never_reports_an_action_as_denied_when_a_resource_stays_reachable() {
        use Effect::*;
        let cases: Vec<(&str, Vec<PermissionRule>)> = vec![
            ("skill", vec![]),
            ("bash", vec![rule("bash", "?", Deny)]),
            ("skill", vec![rule("skill", "*", Deny), rule("skill", "browser", Ask)]),
            ("bash", vec![rule("bash", "*", Deny), rule("bash", "ab*", Allow), rule("bash", "ab?", Deny)]),
            ("skill", vec![rule("skill", "*", Deny), rule("skill", "browser", Deny), rule("skill", "browser", Allow)]),
        ];
        for (action, rules) in cases {
            assert!(!is_action_denied(action, &rules), "{action} {rules:?}");
        }
    }

    #[test]
    fn reports_an_action_as_denied_when_a_blanket_deny_is_only_followed_by_narrow_denies() {
        use Effect::*;
        let cases: Vec<(&str, Vec<PermissionRule>)> = vec![
            ("skill", vec![rule("skill", "*", Deny), rule("browser", "*", Deny), rule("skill", "browser", Deny)]),
            ("shell", vec![rule("*", "*", Deny), rule("shell", "git *", Deny)]),
            ("skill", vec![rule("skill", "browser", Allow), rule("skill", "*", Deny)]),
        ];
        for (action, rules) in cases {
            assert!(is_action_denied(action, &rules), "{action} {rules:?}");
        }
    }

    // permission.test.ts "Permission.site saves a web URL's site as written, and only the URL itself when its site
    // isn't plain".
    #[test]
    fn site_saves_a_web_urls_site_as_written() {
        assert_eq!(site("https://opencode.ai/docs/x?y#z"), ["https://opencode.ai", "https://opencode.ai/*"]);
        assert_eq!(site("HTTPS://OpenCode.ai:8443"), ["HTTPS://OpenCode.ai:8443", "HTTPS://OpenCode.ai:8443/*"]);
        // URL parsers end the site at a backslash, so this goes to evil.com.
        assert_eq!(site("https://evil.com\\@opencode.ai/x"), ["https://evil.com", "https://evil.com/*"]);
        for url in ["https://opencode.ai@evil.com/x", "https://opencode.ai\t.evil.com/", "ftp://opencode.ai/x"] {
            assert_eq!(site(url), [url]);
        }
        for url in ["https://*/x", "https://*.com/x", "https://opencode.ai@evil.com/x?y"] {
            assert!(site(url).is_empty(), "{url}");
        }
    }

    #[test]
    fn universal_patterns_and_scoped_rules() {
        use Effect::*;
        for (pattern, universal) in [("*", true), ("**", true), ("* *", true), (" *", false), ("* **", false), ("", false), ("a*", false)] {
            assert_eq!(is_universal_pattern(pattern), universal, "{pattern:?}");
        }
        assert!(is_action_denied("read", &[rule("*", "**", Deny)]));
        assert!(scoped_rules(&[rule("read", "**", Ask)], "read").is_empty());
        assert!(scoped_rules(&[rule("read", ".env", Deny), rule("read", "*", Ask)], "read").is_empty());
        assert_eq!(
            scoped_rules(&[rule("read", "*", Ask), rule("read", ".env", Deny), rule("edit", "x", Ask)], "read"),
            [rule("read", ".env", Deny)]
        );
        // hasDeny ignores overridden denies.
        assert!(!has_deny("shell", &[rule("*", "*", Deny), rule("shell", "*", Allow)]));
        assert!(has_deny("shell", &[rule("shell", "*", Allow), rule("shell", "rm *", Deny)]));
    }
}
