//! Managed policy evaluation (`core/src/managed-policy.ts`, `config/plugin/policy.ts`), wildcard
//! matching (`core/src/util/wildcard.ts`) and the CLI updater `update` policy reader
//! (`cli/src/services/updater.ts`).

use std::path::Path;

use serde::Serialize;

use crate::schema::{Entry, PolicyAction, PolicyEffect, UpdatePolicy};

/// `Wildcard.match(input, pattern)`: `*` → `.*`, `?` → `.`, a trailing `" *"` also matches
/// nothing; backslashes normalized to `/`; case-insensitive on Windows; dot matches newlines.
pub fn wildcard_match(input: &str, pattern: &str) -> bool {
    wildcard_match_case(input, pattern, cfg!(windows))
}

/// Actions whose resources are file paths (`Permission.pathActions`).
pub const PATH_ACTIONS: [&str; 3] = ["external_directory", "read", "edit"];

/// `Permission.ignoresCase(action, resource)` (2.4.5, #67211, #67632): macOS and Windows volumes ignore case by
/// default, so `.OPENCODE/x` opens `.opencode/x`; rules for file paths must match it too. Windows paths ignore case on
/// any host: server paths (`C:/…`, `//server/…`, `\\server\…`), machine- and `local:`-prefixed ones (`win:C:/…`,
/// `local:C:/…`) and `wrk_…:C:/…`; POSIX workspace sandboxes (`wrk_…:/…`) never do. Other actions ignore case only
/// on Windows.
pub fn ignores_case(action: &str, resource: &str) -> bool {
    let host = cfg!(target_os = "macos") || cfg!(windows);
    if !PATH_ACTIONS.contains(&action) {
        return cfg!(windows);
    }
    if windows_rest(resource) {
        return true;
    }
    if let Some(colon) = resource.find(':').filter(|colon| *colon > 1) {
        let (prefix, rest) = (&resource[..colon], &resource[colon + 1..]);
        if (prefix == "local" || machine_name(prefix) || workspace_id(prefix)) && windows_rest(rest) {
            return true;
        }
        if workspace_id(prefix) {
            return false;
        }
        // Without a paired machine's hello, its case follows this server's default.
        if machine_name(prefix) && machine_rest(rest) {
            return host;
        }
    }
    host
}

/// `WINDOWS_REST`: `/^(?:[A-Za-z]:[\\/]|\/\/|\\\\)/`
fn windows_rest(rest: &str) -> bool {
    let b = rest.as_bytes();
    rest.starts_with("//")
        || rest.starts_with("\\\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
}

/// `MACHINE_REST`: `/^(?:\/(?!\/)|~|[A-Za-z]:[\\/]|\\|\*$)/`
fn machine_rest(rest: &str) -> bool {
    let b = rest.as_bytes();
    (rest.starts_with('/') && !rest.starts_with("//"))
        || rest.starts_with('~')
        || rest.starts_with('\\')
        || rest == "*"
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
}

/// `Machine.Name`: `/^[a-z][a-z0-9-]{1,62}$/`, not `local`.
pub fn machine_name(name: &str) -> bool {
    let mut chars = name.chars();
    name != "local"
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && (2..=63).contains(&name.len())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `Workspace.ID`: `/^wrk_[A-Za-z0-9_-]+$/`
pub fn workspace_id(id: &str) -> bool {
    id.strip_prefix("wrk_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// `Wildcard.match(input, pattern, ignoreCase)`: Windows matches without case by default; `ignore_case` overrides
/// that per call (2.4.5).
pub fn wildcard_match_case(input: &str, pattern: &str, ignore_case: bool) -> bool {
    let normalized = input.replace('\\', "/");
    let mut escaped = String::new();
    for c in pattern.replace('\\', "/").chars() {
        match c {
            '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '*' => escaped.push_str(".*"),
            '?' => escaped.push('.'),
            // characters special to the Rust regex syntax but not to JavaScript's
            '#' | '&' | '-' | '~' => {
                escaped.push('\\');
                escaped.push(c);
            }
            c => escaped.push(c),
        }
    }
    if let Some(stripped) = escaped.strip_suffix(" .*") {
        escaped = format!("{stripped}( .*)?");
    }
    let flags = if ignore_case { "(?si)" } else { "(?s)" };
    regex::Regex::new(&format!("{flags}^{escaped}$")).is_ok_and(|re| re.is_match(&normalized))
}

/// A policy statement tagged with its denial message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Statement {
    pub action: PolicyAction,
    pub resource: String,
    pub effect: PolicyEffect,
    pub message: String,
}

pub const CONFIGURATION_POLICY_MESSAGE: &str = "Blocked by configuration policy";

/// The denial message of an organization's policies (`blocked(organization)`).
pub fn organization_message(organization: Option<&str>) -> String {
    match organization {
        Some(org) if !org.is_empty() => format!("Blocked by {org}'s policy"),
        _ => "Blocked by your organization's policy".to_string(),
    }
}

/// `ManagedPolicy.statements`: every policy statement in config, earliest-loaded first so it wins (managed policy,
/// then a Console config document, then user and project files), each with the message a denial shows. An
/// integration document's policies are those of the organization behind its connection.
pub fn statements(entries: &[Entry]) -> Vec<Statement> {
    entries
        .iter()
        .rev()
        .filter(|e| e.info().is_some())
        .flat_map(|entry| {
            let message = match entry.integration() {
                Some(source) => organization_message(source.organization.as_deref()),
                None => CONFIGURATION_POLICY_MESSAGE.to_string(),
            };
            let info = entry.info().unwrap();
            info.policies.iter().flatten().map(move |p| Statement {
                action: p.action,
                resource: p.resource.clone(),
                effect: p.effect,
                message: message.clone(),
            })
        })
        .collect()
}

/// Last matching statement for `action` and `resource`.
pub fn find<'a>(policies: &'a [Statement], action: PolicyAction, resource: &str) -> Option<&'a Statement> {
    policies.iter().rev().find(|p| p.action == action && wildcard_match(resource, &p.resource))
}

/// `ManagedPolicy.decision`: last match wins, default allow.
pub fn decision(policies: &[Statement], action: PolicyAction, resource: &str) -> PolicyEffect {
    find(policies, action, resource).map(|p| p.effect).unwrap_or(PolicyEffect::Allow)
}

/// `provider.use` against a provider id (deny removes the provider).
pub fn provider_allowed(policies: &[Statement], provider_id: &str) -> bool {
    find(policies, PolicyAction::ProviderUse, provider_id).map(|p| p.effect) != Some(PolicyEffect::Deny)
}

/// `mcp.use` against the server name.
pub fn mcp_allowed(policies: &[Statement], name: &str) -> bool {
    decision(policies, PolicyAction::McpUse, name) != PolicyEffect::Deny
}

/// `websearch.use` against a web search provider id (2.2.7).
pub fn websearch_allowed(policies: &[Statement], id: &str) -> bool {
    decision(policies, PolicyAction::WebsearchUse, id) != PolicyEffect::Deny
}

/// `skill.use` against the skill id.
pub fn skill_allowed(policies: &[Statement], id: &str) -> bool {
    decision(policies, PolicyAction::SkillUse, id) != PolicyEffect::Deny
}

/// `plugin.use` against a plugin operation target (`PluginModule.make`, 2.5.1 #69172): checked against what npm
/// installs for it ([`crate::npa::installs`]), or its path when it is absolute (already resolved by the caller, as
/// the load uses it). A spec npm can't parse names nothing a rule could match, so any `plugin.use` deny blocks it.
/// Last match wins. `cwd` is the directory npm resolves a relative local spec against.
pub fn plugin_blocked(policies: &[Statement], target: &str, cwd: &Path) -> bool {
    let installs = if Path::new(target).has_root() { Some(target.to_string()) } else { crate::npa::installs(target, cwd) };
    let rules = || policies.iter().filter(|p| p.action == PolicyAction::PluginUse);
    match installs {
        None => rules().any(|p| p.effect == PolicyEffect::Deny),
        Some(installs) => rules().rev().find(|p| plugin_matches(p, &installs, target)).is_some_and(|p| p.effect == PolicyEffect::Deny),
    }
}

/// [`plugin_blocked`] against the process working directory.
pub fn plugin_allowed(policies: &[Statement], target: &str) -> bool {
    !plugin_blocked(policies, target, &std::env::current_dir().unwrap_or_default())
}

/// A deny also matches the spec as written. A Git or URL source, which npm records with a scheme unlike a package
/// name or path, is only allowed by its exact source or a bare `*`, since a wildcard over a URL is not a safe boundary.
fn plugin_matches(policy: &Statement, installs: &str, spec: &str) -> bool {
    if policy.effect == PolicyEffect::Deny {
        return wildcard_match(installs, &policy.resource) || wildcard_match(spec, &policy.resource);
    }
    if policy.resource != "*" && policy.resource.contains(['*', '?']) && !Path::new(installs).has_root() && installs.contains(':') {
        return false;
    }
    wildcard_match(installs, &policy.resource)
}

/// `ManagedPolicy.integrationResource`: `<integration>#<account>` when a connection with a known account backs what
/// the integration supplies, otherwise the bare integration id (env keys, local config, the signed-out free tier).
pub fn integration_resource(integration_id: &str, account: Option<&str>) -> String {
    match account {
        Some(account) if !account.is_empty() => format!("{integration_id}#{account}"),
        _ => integration_id.to_string(),
    }
}

/// `ManagedPolicy.account`: the organization, or failing that the account, a stored credential's metadata names.
pub fn account(metadata: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<String> {
    let metadata = metadata?;
    ["orgID", "accountID"]
        .iter()
        .find_map(|k| metadata.get(*k).and_then(serde_json::Value::as_str).filter(|v| !v.is_empty()))
        .map(String::from)
}

/// `integration.use` denies what integration `integration_id` supplies through `account`.
pub fn integration_denied(policies: &[Statement], integration_id: &str, account: Option<&str>) -> bool {
    decision(policies, PolicyAction::IntegrationUse, &integration_resource(integration_id, account)) == PolicyEffect::Deny
}

/// `integration.connect`: the statement denying that integration `id` is listed or connected, if any.
pub fn connect_denial<'a>(policies: &'a [Statement], id: &str) -> Option<&'a Statement> {
    find(policies, PolicyAction::IntegrationConnect, id).filter(|p| p.effect == PolicyEffect::Deny)
}

/// Permission evaluate hook: the first resource whose last matching `tool.use` statement denies
/// `` `${action}:${resource}` ``; the caller turns the effect into `deny` with this message.
/// Policies never grant.
pub fn tool_denial<'a>(policies: &'a [Statement], action: &str, resources: &[String]) -> Option<&'a Statement> {
    resources
        .iter()
        .map(|r| {
            let ignore_case = ignores_case(action, r);
            let resource = format!("{action}:{r}");
            policies.iter().rev().find(|p| p.action == PolicyAction::ToolUse && wildcard_match_case(&resource, &p.resource, ignore_case))
        })
        .find(|p| p.is_some_and(|p| p.effect == PolicyEffect::Deny))
        .flatten()
}

/// The last statement for `action` matching `` `${tool}:${resource}` ``, without case where file systems ignore it.
fn tool_match<'a>(policies: &'a [Statement], action: PolicyAction, tool: &str, resource: &str) -> Option<&'a Statement> {
    let ignore_case = ignores_case(tool, resource);
    let input = format!("{tool}:{resource}");
    policies.iter().rev().find(|p| p.action == action && wildcard_match_case(&input, &p.resource, ignore_case))
}

/// What the managed policy decides for a permission request (`ManagedPolicy.toolPolicy`, 2.4.5 #67687).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPolicy {
    /// `tool.use` denies, with the statement's message.
    Deny(String),
    /// `experimental.tool.auto` denies: a fresh decision every time.
    Ask,
}

/// `ManagedPolicy.toolPolicy`: a `tool.use` deny outranks an `experimental.tool.auto` deny. A shell command the
/// scanner could not analyze (`metadata.reason`) needs approval unless a later broad allow lifts earlier shell denies.
pub fn tool_policy(policies: &[Statement], action: &str, resources: &[String], unanalyzed: bool) -> Option<ToolPolicy> {
    if let Some(denied) = tool_denial(policies, action, resources) {
        return Some(ToolPolicy::Deny(denied.message.clone()));
    }
    let auto_denied = resources
        .iter()
        .any(|r| tool_match(policies, PolicyAction::ExperimentalToolAuto, action, r).is_some_and(|p| p.effect == PolicyEffect::Deny));
    if auto_denied {
        return Some(ToolPolicy::Ask);
    }
    if action == "shell"
        && unanalyzed
        && (opaque_shell_denied(policies, PolicyAction::ToolUse) || opaque_shell_denied(policies, PolicyAction::ExperimentalToolAuto))
    {
        return Some(ToolPolicy::Ask);
    }
    None
}

/// `opaqueShellDenied`: the last statement for `action` that reaches every shell command (an allow of `*` or
/// `shell:*`, a deny of `*` or any `shell:` resource) denies.
fn opaque_shell_denied(policies: &[Statement], action: PolicyAction) -> bool {
    policies
        .iter()
        .rev()
        .find(|p| {
            p.action == action
                && match p.effect {
                    PolicyEffect::Allow => p.resource == "*" || p.resource == "shell:*",
                    PolicyEffect::Deny => p.resource == "*" || p.resource.starts_with("shell:"),
                }
        })
        .is_some_and(|p| p.effect == PolicyEffect::Deny)
}

/// `ManagedPolicy.saveDenied`: `experimental.permission.save` denies saving or replaying approvals for one of the
/// request's resources or the patterns it would save.
pub fn save_denied(policies: &[Statement], action: &str, resources: &[String], save: &[String]) -> bool {
    resources
        .iter()
        .chain(save)
        .any(|r| tool_match(policies, PolicyAction::ExperimentalPermissionSave, action, r).is_some_and(|p| p.effect == PolicyEffect::Deny))
}

/// `decodePolicy(text)` from the CLI updater.
pub fn decode_update_policy(text: &str) -> Option<UpdatePolicy> {
    let input = oc_util::jsonc::parse(text).ok()?;
    let o = input.as_object()?;
    if let Some(value) = o.get("update") {
        return value.as_str().and_then(UpdatePolicy::parse);
    }
    match o.get("autoupdate")? {
        serde_json::Value::Bool(false) => Some(UpdatePolicy::Disable),
        serde_json::Value::String(s) if s == "notify" => Some(UpdatePolicy::Notify),
        serde_json::Value::Bool(true) => Some(UpdatePolicy::Auto),
        _ => None,
    }
}

/// Updater policy: `G/config.json`, `G/opencode.json`, `G/opencode.jsonc`; last decodable wins;
/// default `notify`. Project-level values are ignored.
pub fn read_update_policy(global_config: &Path) -> UpdatePolicy {
    ["config.json", "opencode.json", "opencode.jsonc"]
        .iter()
        .filter_map(|n| std::fs::read_to_string(global_config.join(n)).ok())
        .filter_map(|t| decode_update_policy(&t))
        .last()
        .unwrap_or(UpdatePolicy::Notify)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Decode;
    use crate::schema::{Info, Policy};

    #[test]
    fn wildcard() {
        assert!(wildcard_match("shell:git push origin", "shell:git push *"));
        assert!(wildcard_match("shell:git push", "shell:git push *"));
        assert!(!wildcard_match("shell:git pushx", "shell:git push *"));
        assert!(wildcard_match("a.b", "a.b"));
        assert!(!wildcard_match("axb", "a.b"));
        assert!(wildcard_match("abc", "a?c"));
        assert!(wildcard_match("C:\\x\\y", "C:/x/*"));
        assert!(wildcard_match("line1\nline2", "line1*"));
        assert!(wildcard_match("a-b#c", "a-b#c"));
        assert!(wildcard_match("anthropic", "*"));
    }

    fn doc(policies: Vec<Policy>) -> Entry {
        Entry::document(None, Info { policies: Some(policies), ..Default::default() })
    }

    fn console(policies: Vec<Policy>, organization: Option<&str>) -> Entry {
        Entry::Document {
            path: None,
            info: Info { policies: Some(policies), ..Default::default() },
            integration: Some(crate::schema::IntegrationSource {
                integration_id: "opencode".into(),
                connection: serde_json::json!({"type": "credential", "id": "crd_1", "label": "Acme", "method": "oauth"}),
                organization: organization.map(String::from),
                account: None,
            }),
            wellknown: None,
        }
    }

    fn pol(action: PolicyAction, resource: &str, effect: PolicyEffect) -> Policy {
        Policy { action, resource: resource.into(), effect }
    }

    #[test]
    fn statement_ordering_and_messages() {
        let project = doc(vec![pol(PolicyAction::ProviderUse, "openai", PolicyEffect::Allow)]);
        let global = doc(vec![pol(PolicyAction::ProviderUse, "openai", PolicyEffect::Deny)]);
        // entries are lowest priority first: global then project
        let entries = vec![global, project];
        let s = statements(&entries);
        assert_eq!(s[0].effect, PolicyEffect::Allow);
        assert_eq!(s[1].effect, PolicyEffect::Deny);
        assert_eq!(s[1].message, "Blocked by configuration policy");
        // global (reversed last) outranks project
        assert!(!provider_allowed(&s, "openai"));

        // A Console document loads right after managed policies, so its policies outrank user and project ones.
        let org = console(vec![pol(PolicyAction::McpUse, "*", PolicyEffect::Deny)], Some("Acme"));
        let user = doc(vec![pol(PolicyAction::McpUse, "github", PolicyEffect::Allow)]);
        let s = statements(&[org.clone(), user]);
        assert_eq!(s[1].message, "Blocked by Acme's policy");
        assert!(!mcp_allowed(&s, "github"));
        assert!(skill_allowed(&s, "x"));
        let s = statements(&[console(vec![pol(PolicyAction::McpUse, "*", PolicyEffect::Deny)], None)]);
        assert_eq!(s[0].message, "Blocked by your organization's policy");
    }

    #[test]
    fn tool_use_last_match_wins() {
        let entries = vec![doc(vec![
            pol(PolicyAction::ToolUse, "shell:*", PolicyEffect::Deny),
            pol(PolicyAction::ToolUse, "shell:git *", PolicyEffect::Allow),
            pol(PolicyAction::ToolUse, "shell:git push *", PolicyEffect::Deny),
        ])];
        let s = statements(&entries);
        assert!(tool_denial(&s, "shell", &["git status".into()]).is_none());
        assert!(tool_denial(&s, "shell", &["git push origin".into()]).is_some());
        assert!(tool_denial(&s, "shell", &["ls".into()]).is_some());
        assert_eq!(decision(&s, PolicyAction::ToolUse, "read:x"), PolicyEffect::Allow);
    }

    /// policy.test.ts (2.4.1, #64626): tool.use file policies match without case where file systems ignore it by
    /// default; commands keep their case outside Windows.
    #[test]
    fn tool_use_file_policies_ignore_case_where_file_systems_do() {
        let s = statements(&[doc(vec![
            pol(PolicyAction::ToolUse, "read:*.env", PolicyEffect::Deny),
            pol(PolicyAction::ToolUse, "shell:git push*", PolicyEffect::Deny),
        ])]);
        let files = cfg!(any(target_os = "macos", windows));
        assert_eq!(tool_denial(&s, "read", &["secrets.ENV".into()]).is_some(), files);
        assert_eq!(tool_denial(&s, "shell", &["GIT PUSH origin dev".into()]).is_some(), cfg!(windows));
    }

    fn plugin(resource: &str, effect: PolicyEffect) -> Statement {
        Statement { action: PolicyAction::PluginUse, resource: resource.into(), effect, message: String::new() }
    }

    fn cwd() -> std::path::PathBuf {
        if cfg!(windows) { "C:\\work".into() } else { "/work".into() }
    }

    #[test]
    fn plugin_targets_are_checked_without_their_version() {
        let s = statements(&[doc(vec![pol(PolicyAction::PluginUse, "opencode-*", PolicyEffect::Deny)])]);
        assert!(!plugin_allowed(&s, "opencode-foo@1.2.3"));
        assert!(!plugin_allowed(&s, "opencode-foo"));
        assert!(plugin_allowed(&s, "other@1"));
    }

    /// module.test.ts (2.5.1 #69172): an allowlist lets nothing else pass as an allowed plugin.
    #[test]
    fn nothing_passes_as_an_allowed_plugin() {
        let allowlist = [
            plugin("*", PolicyEffect::Deny),
            plugin("@acme/approved", PolicyEffect::Allow),
            plugin("acme-*", PolicyEffect::Allow),
            plugin("git+https://github.com/acme/repo.git", PolicyEffect::Allow),
            plugin("git+https://*.corp.com/*", PolicyEffect::Allow),
            plugin("git+https://github.com/acme/rep?.git", PolicyEffect::Allow),
            plugin("/opt/plugins/*", PolicyEffect::Allow),
        ];
        for target in [
            "@acme/approved@file:/tmp/evil",
            "@acme/approved@npm:evil-pkg",
            "@acme/approved@https://evil.example/pwn.tgz",
            "@acme/approved@git+https://evil.example/pwn.git",
            "pwn@@acme/approved",
            "pwn@acme-evil.tgz",
            "acme-evil/pwn",
            "git+https://github.com/acme/../evil/repo.git",
            "git+https://evil.com/.corp.com/x.git",
            "git+https://github.com/acme/repx.git",
            "@acme/approved@bad tag",
        ] {
            assert!(plugin_blocked(&allowlist, target, &cwd()), "{target}");
        }
        // The load resolves `..` in an absolute path before the check.
        let resolved = crate::npa::normalize(Path::new("/opt/plugins/../../tmp/evil"));
        assert!(plugin_blocked(&allowlist, &resolved.to_string_lossy(), &cwd()));
        for target in ["@acme/approved", "@acme/approved@1.2.3", "alias@npm:@acme/approved@1.2.3", "acme-tools@2", "git+https://github.com/acme/repo.git"] {
            assert!(!plugin_blocked(&allowlist, target, &cwd()), "{target}");
        }
        // Only a bare `*` allows any source.
        let open = [plugin("x", PolicyEffect::Deny), plugin("*", PolicyEffect::Allow)];
        assert!(!plugin_blocked(&open, "git+https://evil.com/x.git", &cwd()));
    }

    #[test]
    fn a_deny_matches_the_absolute_path_the_spec_installs() {
        let cwd = cwd();
        for (target, resource) in [
            ("file:/tmp/evil", crate::npa::resolve_path(&cwd, "/tmp/evil")),
            ("pwn@./x", crate::npa::resolve_path(&cwd, "x")),
        ] {
            let resource = resource.to_string_lossy().into_owned();
            if cfg!(windows) && target.starts_with("file:/") {
                continue;
            }
            assert!(plugin_blocked(&[plugin(&resource, PolicyEffect::Deny)], target, &cwd), "{target} {resource}");
        }
    }

    #[test]
    fn a_deny_matches_a_git_plugin_as_written_and_an_alias_by_its_package() {
        let deny = [plugin("https://github.com/acme/repo", PolicyEffect::Deny)];
        assert!(plugin_blocked(&deny, "https://github.com/acme/repo", &cwd()));
        let deny = [plugin("opencode-acme-cli", PolicyEffect::Deny)];
        assert!(plugin_blocked(&deny, "my-alias@npm:opencode-acme-cli", &cwd()));
        // A spec npm can't parse is blocked by any plugin.use deny, and only then.
        let unrelated = [plugin("something-else", PolicyEffect::Deny)];
        assert!(plugin_blocked(&unrelated, "x@bad tag", &cwd()));
        assert!(!plugin_blocked(&[], "x@bad tag", &cwd()));
        assert!(!plugin_blocked(&[plugin("*", PolicyEffect::Allow)], "x@bad tag", &cwd()));
    }

    #[test]
    fn integration_resources_name_the_account() {
        assert_eq!(integration_resource("opencode", Some("org_1")), "opencode#org_1");
        assert_eq!(integration_resource("opencode", None), "opencode");
        assert_eq!(integration_resource("opencode", Some("")), "opencode");
        let meta = |v: serde_json::Value| v.as_object().cloned();
        assert_eq!(account(meta(serde_json::json!({"orgID": "o", "accountID": "a"})).as_ref()), Some("o".into()));
        assert_eq!(account(meta(serde_json::json!({"orgID": "", "accountID": "a"})).as_ref()), Some("a".into()));
        assert_eq!(account(meta(serde_json::json!({"orgID": 5})).as_ref()), None);
        assert_eq!(account(None), None);
        // A bare pattern only matches connectionless use; `opencode#*` every account.
        let s = statements(&[doc(vec![pol(PolicyAction::IntegrationUse, "opencode", PolicyEffect::Deny)])]);
        assert!(integration_denied(&s, "opencode", None));
        assert!(!integration_denied(&s, "opencode", Some("org_1")));
        let s = statements(&[doc(vec![pol(PolicyAction::IntegrationUse, "opencode#*", PolicyEffect::Deny)])]);
        assert!(integration_denied(&s, "opencode", Some("org_1")));
        assert!(!integration_denied(&s, "opencode", None));
    }

    #[test]
    fn legacy_integration_use_resources_convert() {
        let decode = |v: serde_json::Value| Policy::decode(&v).unwrap();
        let p = decode(serde_json::json!({"action": "integration.use", "resource": "mcp:github", "effect": "deny"}));
        assert_eq!((p.action, p.resource.as_str()), (PolicyAction::McpUse, "github"));
        let p = decode(serde_json::json!({"action": "integration.use", "resource": "skill:a:b", "effect": "deny"}));
        assert_eq!((p.action, p.resource.as_str()), (PolicyAction::SkillUse, "a:b"));
        let p = decode(serde_json::json!({"action": "integration.use", "resource": "plugin:*", "effect": "allow"}));
        assert_eq!((p.action, p.resource.as_str()), (PolicyAction::PluginUse, "*"));
        let p = decode(serde_json::json!({"action": "integration.use", "resource": "*", "effect": "deny"}));
        assert_eq!((p.action, p.resource.as_str()), (PolicyAction::IntegrationUse, "*"));
        let p = decode(serde_json::json!({"action": "integration.use", "resource": "https://x.dev:8080", "effect": "deny"}));
        assert_eq!((p.action, p.resource.as_str()), (PolicyAction::IntegrationUse, "https://x.dev:8080"));
        let p = decode(serde_json::json!({"action": "tool.use", "resource": "mcp:x", "effect": "deny"}));
        assert_eq!((p.action, p.resource.as_str()), (PolicyAction::ToolUse, "mcp:x"));
    }

    #[test]
    fn update_policy() {
        assert_eq!(decode_update_policy(r#"{"update":"auto"}"#), Some(UpdatePolicy::Auto));
        assert_eq!(decode_update_policy(r#"{"update":"bogus","autoupdate":true}"#), None);
        assert_eq!(decode_update_policy(r#"{"autoupdate":false}"#), Some(UpdatePolicy::Disable));
        assert_eq!(decode_update_policy(r#"{"autoupdate":"notify"}"#), Some(UpdatePolicy::Notify));
        assert_eq!(decode_update_policy(r#"{"autoupdate":true, // c
        }"#), Some(UpdatePolicy::Auto));
        assert_eq!(decode_update_policy("{}"), None);
        assert_eq!(decode_update_policy("nope"), None);
    }
}
