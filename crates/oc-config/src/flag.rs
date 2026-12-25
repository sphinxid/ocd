//! Feature flags (`schema/src/config/flag.ts`, `core/src/flag/resolve.ts`, 2.4.3): one registry of experimental
//! features, each read with [`enabled`]. A flag is on in local and dev builds and off in released ones;
//! `experimental.<key>` in config and `OPENCODE_FLAGS` override that, and `OPENCODE_FLAGS=all` or
//! `experimental.all_flags: true` turn every flag on except the opt-in-only ones ([`OPT_IN_ONLY`]), which must be
//! named and are off by default on every channel. Local-only flags ([`LOCAL_ONLY`]) stay off outside local and dev
//! builds whatever the environment or config say; ocd is a release-channel build, so they never turn on.
//!
//! 2.4.1 removed the `automations`, `video_generate` and `mcp_events` flags (and the `schedules` alias) because those
//! features are on by default there: MCP Events are on for every connection, automations read the top-level
//! `automations` setting (`oc_core::automation::settings_of`), and video generation is on while a connected provider
//! has a video model (`experimental.video_generate: false` turns the tool off).
//!
//! 2.5.1 adds `model_promotions`, `model_speeds` (back, opt-in only), `litellm`, `identities`, `mcp_apps` and
//! `env_secrets` (opt-in only), removes `google_ai_plan` (its sign-in is on in every build) and makes `codemode_repl`
//! an ordinary flag, so `all` and `all_flags` turn it on too.
//!
//! 2.6.4 adds `session_asset`, `subagent_join`, `codemode_shell_timeout`, `portkey`, `bifrost`, `identity_status`,
//! `no_project` and `sidebar_multi_select`, and `codemode_wait` and `idle_compaction` (opt-in only). It removes
//! `litellm`, `identities` and `mcp_skills`: LiteLLM, identities and MCP server skills are on in every build.
//!
//! 2.6.7 adds `litellm_gateways` and graduates `identity_status` (an OpenID Connect identity nobody is signed in to
//! always reports a sign-in as needed). It also removes `codemode_wait`, `idle_compaction` and `env_secrets` with
//! their features; ocd still registers those three until their features go.

use indexmap::IndexMap;

use crate::schema::Entry;

/// The `OPENCODE_FLAGS` entry that enables all flags except opt-in-only flags, as in `all,-media_blob`. It is not a
/// flag key.
pub const WILDCARD: &str = "all";

/// Every feature flag, by key, with what it turns on (`ConfigFlag.registry`, in its order).
pub const REGISTRY: &[(&str, &str)] = &[
    (
        "todo",
        "Enable the experimental todowrite tool. Off by default in every build, including local and dev; opt in with OPENCODE_FLAGS=todo or experimental.todo: true.",
    ),
    ("media_blob", "Store new session media once in a deduplicated blob table instead of inline in every message row."),
    (
        "session_asset",
        "List the images, videos, audio and documents a session shows at GET /api/experimental/session/:sessionID/asset, from a server-side index that session.asset.* events keep current.",
    ),
    ("artifacts", "Enable experimental artifacts backed by pluggable providers."),
    (
        "console_watches",
        "Watch Slack threads, GitHub pull requests, issues, commits and Actions runs, and the workspace's MCP servers' events through OpenCode Console, and wake sessions when they change.",
    ),
    (
        "model_promotions",
        "Send a model's promotion from models.dev with it (free, or a share off its price until a day), for the model picker to show what's on offer.",
    ),
    (
        "model_speeds",
        "Offer a model's faster and slower service tiers (fast, flex…) as speeds of that model: one entry in the model picker with a speed selector, instead of a separate entry per tier such as gpt-5.5-fast.",
    ),
    ("full_codemode", "Enable the full Code Mode work in progress."),
    (
        "codemode_wait",
        "Offer the wait tool for background jobs. Requires full Code Mode and explicit opt-in on every channel.",
    ),
    (
        "subagent_join",
        "Let subagent work join before it reports: mark a shell persistent to keep it running after its session reports, and stop offering the wait tool.",
    ),
    (
        "codemode_repl",
        "Keep Code Mode top-level declarations alive across execute calls within a session, persisted to SQLite with lazy unloading of cold bindings. Requires full_codemode.",
    ),
    (
        "codemode_shell_timeout",
        "Give the shell tool in Code Mode a `timeout` (default 10 minutes, max 2 hours) that stops the command and returns its output so far with `timedOut: true`, instead of letting it run until it exits.",
    ),
    (
        "codemode_agents",
        "Let Code Mode scripts start subagents with agent() and make single model calls with llm(), each optionally returning a value checked against a schema, so one script can fan work out, verify it and combine the results.",
    ),
    (
        "machines",
        "Let a tool path name a machine, as in gpu:/work/train.py, and act on that machine's files and processes.",
    ),
    (
        "home_memory",
        "Give sessions a shared global memory/, docs/ and scripts/ workspace the agent can use freely, tidied by a daily maintenance session that reads recent conversations across projects.",
    ),
    (
        "project_overlay",
        "Load a personal config dir for each project from ~/.config/opencode/project/<project-id>/, read like an extra .opencode dir that ranks above the repo's own.",
    ),
    (
        "opencode_api",
        "Let Code Mode scripts call the OpenCode HTTP API with fetch(\"opencode:///api/...\"), in-process and already signed in, with calls checked as the equivalent opencode api shell command. On by default in local and dev builds and unavailable in releases.",
    ),
    (
        "idle_compaction",
        "Prepare a summary for idle sessions with at least 200k input tokens before the prompt cache expires and use it on a cold resume. Off by default in every build.",
    ),
    (
        "compaction_jobs",
        "List a session's subagents, with their session IDs, and its running background jobs in its compaction checkpoints, so the agent can still continue or account for them after compacting.",
    ),
    (
        "sqlite_fts",
        "Build an SQLite full-text index of session titles and message text in the background, and enable the opencode.session.search and opencode.session.read tools. The index covers every session in the database and starts while any loaded location enables it; SQLite keeps it current from then on, also after this is turned off.",
    ),
    ("litellm_gateways", "Connect named LiteLLM gateways separately, each with its own browser sign-in and model catalog."),
    (
        "portkey",
        "Offer Portkey in /connect and load the models a Portkey API key can use from its Model Catalog, with limits, capabilities and prices from models.dev.",
    ),
    (
        "bifrost",
        "Offer Bifrost in /connect and load the models a Bifrost virtual key can use from the gateway, with its limits and prices and capabilities from models.dev.",
    ),
    (
        "browser_stream_tunnel",
        "Stream remote desktop browser TCP traffic over one prewarmed, ticket-authenticated binary WebSocket per live browser attachment instead of per-chunk RPC.",
    ),
    (
        "rich_media",
        "In the TUI, show videos inline, in a fullscreen viewer and in picture-in-picture, and attach videos to prompts.",
    ),
    (
        "mcp_apps",
        "Show MCP Apps (the io.modelcontextprotocol/ui extension) in the desktop app: the interactive view an MCP server attaches to a tool draws in a sandboxed frame under the call, and can call that server's tools with the session's permissions. Tools the server shows only to its app are hidden from the model.",
    ),
    ("no_project", "Start desktop sessions without choosing a project, each in its own persistent working directory."),
    (
        "sidebar_multi_select",
        "In the desktop and web app sidebar, select several sessions or tabs with shift-click and cmd/ctrl-click and act on them together: archive, delete, pin, mute, mark read, regenerate titles and close tabs.",
    ),
    (
        "env_secrets",
        "Store write-only environment secrets, inject them into shell commands and scrub them from tool output. Off by default in every build, including local and dev; opt in with OPENCODE_FLAGS=env_secrets or experimental.env_secrets: true.",
    ),
];

/// `ConfigFlag.ui`: flags the server reports to clients at `GET /api/experimental/flag`, so they can adapt their UI.
pub const UI: &[&str] = &["full_codemode", "mcp_apps", "env_secrets", "sidebar_multi_select", "no_project"];

/// `ConfigFlag.optInOnly`: flags that `all` and `all_flags` skip, off by default on every channel.
pub const OPT_IN_ONLY: &[&str] = &["todo", "codemode_wait", "env_secrets", "model_speeds", "idle_compaction"];

/// `ConfigFlag.localOnly`: flags that stay off outside local and dev builds, whatever `OPENCODE_FLAGS` or config say.
pub const LOCAL_ONLY: &[&str] = &["opencode_api"];

/// The description of `experimental.<key>` in the config schema (`ConfigExperimental.Info`): the registry's, with
/// the build-default note on flags that are neither opt-in-only nor local-only.
pub fn schema_description(key: &str) -> Option<String> {
    let (_, description) = REGISTRY.iter().find(|(k, _)| *k == key)?;
    Some(if OPT_IN_ONLY.contains(&key) || LOCAL_ONLY.contains(&key) {
        description.to_string()
    } else {
        format!("{description} Defaults to on in local and dev builds and off in releases.")
    })
}

/// Where a flag's value came from, highest priority first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Env,
    Config,
    Default,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Env => "env",
            Source::Config => "config",
            Source::Default => "default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub enabled: bool,
    pub source: Source,
}

/// Any other channel, such as a release or a branch preview build, keeps flags off so none turns on by accident.
fn on_by_default(channel: &str) -> bool {
    channel == "local" || channel == "dev"
}

/// `OPENCODE_FLAGS`, a comma-separated list such as `artifacts,-media_blob`: `key` on, `-key` off.
fn overrides_of(overrides: Option<&str>) -> IndexMap<&str, bool> {
    let mut env: IndexMap<&str, bool> = IndexMap::new();
    for item in overrides.unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match item.strip_prefix('-') {
            Some(key) => env.insert(key, false),
            None => env.insert(item, true),
        };
    }
    env
}

/// One flag's state (see [`resolve`]).
fn state(entries: &[Entry], channel: &str, env: &IndexMap<&str, bool>, key: &str) -> State {
    if LOCAL_ONLY.contains(&key) && !on_by_default(channel) {
        return State { enabled: false, source: Source::Default };
    }
    let all = env.get(WILDCARD) == Some(&true);
    let experimental = crate::fold::experimental(entries);
    let all_flags =
        crate::fold::latest(entries, |i| i.experimental.as_ref().and_then(|e| e.all_flags.as_ref())) == Some(&true);
    let opt_in_only = OPT_IN_ONLY.contains(&key);
    let override_ = env.get(key).copied().or((all && !opt_in_only).then_some(true));
    let configured = experimental.and_then(|e| e.flag(key)).or((all_flags && !opt_in_only).then_some(true));
    match (override_, configured) {
        (Some(enabled), _) => State { enabled, source: Source::Env },
        (None, Some(enabled)) => State { enabled, source: Source::Config },
        (None, None) => State { enabled: !opt_in_only && on_by_default(channel), source: Source::Default },
    }
}

/// `FlagResolve.resolve`: `OPENCODE_FLAGS` (`key` or `-key`, then `all`), then `experimental.<key>` from the
/// highest-priority document that sets `experimental`, then `all_flags: true` from the highest-priority document that
/// sets `all_flags` (`false` falls through rather than turning flags off), then on for local and dev builds.
/// Opt-in-only flags skip both wildcards and default to off; local-only flags are off outside local and dev builds.
pub fn resolve(entries: &[Entry], channel: &str, overrides: Option<&str>) -> IndexMap<&'static str, State> {
    let env = overrides_of(overrides);
    REGISTRY.iter().map(|(key, _)| (*key, state(entries, channel, &env, key))).collect()
}

/// [`resolve`] for one key of the registry; `None` for any other key.
pub fn resolve_key(entries: &[Entry], channel: &str, overrides: Option<&str>, key: &str) -> Option<State> {
    let known = REGISTRY.iter().any(|(k, _)| *k == key);
    known.then(|| state(entries, channel, &overrides_of(overrides), key))
}

/// `Flag.enabled(key)` with this build's channel and the process's `OPENCODE_FLAGS`.
pub fn enabled(entries: &[Entry], key: &str) -> bool {
    let overrides = std::env::var("OPENCODE_FLAGS").ok();
    resolve_key(entries, oc_util::version::CHANNEL, overrides.as_deref(), key).is_some_and(|s| s.enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(experimental: serde_json::Value) -> Entry {
        let info = <crate::schema::Info as crate::decode::Decode>::decode(&json!({ "experimental": experimental })).expect("config");
        Entry::Document { path: None, info, integration: None, wellknown: None }
    }

    fn empty_doc() -> Entry {
        let info = <crate::schema::Info as crate::decode::Decode>::decode(&json!({})).expect("config");
        Entry::Document { path: None, info, integration: None, wellknown: None }
    }

    fn get(entries: &[Entry], channel: &str, overrides: Option<&str>, key: &str) -> (bool, &'static str) {
        let s = resolve(entries, channel, overrides)[key];
        (s.enabled, s.source.as_str())
    }

    /// `every(state, local)`: every flag in `state`, except the opt-in-only ones (`todo`, `codemode_wait`,
    /// `env_secrets`, `model_speeds`, `idle_compaction`), which the build defaults and both wildcards leave off, and
    /// the local-only `opencode_api`, given separately (off by default).
    fn every_with(enabled: bool, source: Source, api: State) -> IndexMap<&'static str, State> {
        REGISTRY
            .iter()
            .map(|(k, _)| {
                let state = if OPT_IN_ONLY.contains(k) {
                    State { enabled: false, source: Source::Default }
                } else if LOCAL_ONLY.contains(k) {
                    api
                } else {
                    State { enabled, source }
                };
                (*k, state)
            })
            .collect()
    }

    fn every(enabled: bool, source: Source) -> IndexMap<&'static str, State> {
        every_with(enabled, source, State { enabled: false, source: Source::Default })
    }

    fn with(mut map: IndexMap<&'static str, State>, key: &'static str, enabled: bool, source: Source) -> IndexMap<&'static str, State> {
        map.insert(key, State { enabled, source });
        map
    }

    #[test]
    fn registry_order_and_retired_keys() {
        assert_eq!(
            REGISTRY.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            [
                "todo",
                "media_blob",
                "session_asset",
                "artifacts",
                "console_watches",
                "model_promotions",
                "model_speeds",
                "full_codemode",
                "codemode_wait",
                "subagent_join",
                "codemode_repl",
                "codemode_shell_timeout",
                "codemode_agents",
                "machines",
                "home_memory",
                "project_overlay",
                "opencode_api",
                "idle_compaction",
                "compaction_jobs",
                "sqlite_fts",
                "litellm_gateways",
                "portkey",
                "bifrost",
                "browser_stream_tunnel",
                "rich_media",
                "mcp_apps",
                "no_project",
                "sidebar_multi_select",
                "env_secrets"
            ]
        );
        assert_eq!(resolve(&[], "latest", None).keys().copied().collect::<Vec<_>>(), REGISTRY.iter().map(|(k, _)| *k).collect::<Vec<_>>());
        assert_eq!(REGISTRY.len(), 29);
        // 2.6.7 graduates `identity_status` (its behaviour is the default); 2.6.4 retires `litellm`, `identities` and `mcp_skills` (their features are on in every build; `kong`,
        // `gateway_discovery`, `go_onboarding` and `session_tools` came and went between 2.5.1 and 2.6.4); 2.5.1 retires
        // `google_ai_plan` (2.4.6 retired `model_speeds`, which 2.5.1 brings back); 2.4.5 retires `recommended_api` (its
        // behaviour is the default); 2.4.1 retires `automations`, `video_generate`, `mcp_events` and the `schedules`
        // alias; 2.3.1 retired `background_compaction` and `shell_timeout_background`, 2.3.0 `codemode_vm`.
        let gone = [
            "identity_status",
            "litellm",
            "identities",
            "mcp_skills",
            "kong",
            "session_tools",
            "google_ai_plan",
            "recommended_api",
            "automations",
            "video_generate",
            "mcp_events",
            "schedules",
            "background_compaction",
            "shell_timeout_background",
            "codemode_vm",
        ];
        for gone in gone {
            assert!(!resolve(&[], "dev", Some(gone)).contains_key(gone), "{gone}");
        }
        for gone in ["identity_status", "litellm", "identities", "mcp_skills", "google_ai_plan", "recommended_api", "automations", "video_generate", "mcp_events", "schedules", "nope"] {
            assert_eq!(resolve_key(&[], "dev", Some(gone), gone), None, "{gone}");
        }
    }

    /// `ConfigExperimental.Info`'s annotations: opt-in-only and local-only flags keep the registry's text.
    #[test]
    fn schema_descriptions() {
        assert_eq!(
            schema_description("media_blob").unwrap(),
            "Store new session media once in a deduplicated blob table instead of inline in every message row. Defaults to on in local and dev builds and off in releases."
        );
        assert_eq!(
            schema_description("full_codemode").unwrap(),
            "Enable the full Code Mode work in progress. Defaults to on in local and dev builds and off in releases."
        );
        assert_eq!(schema_description("todo").unwrap(), REGISTRY[0].1);
        // 2.5.1: `codemode_repl` is no longer opt-in only, so it gets the note; `env_secrets` and `model_speeds` are,
        // so they keep the registry's text; `rich_media` gets the note.
        assert_eq!(
            schema_description("codemode_repl").unwrap(),
            "Keep Code Mode top-level declarations alive across execute calls within a session, persisted to SQLite with lazy unloading of cold bindings. Requires full_codemode. Defaults to on in local and dev builds and off in releases."
        );
        assert_eq!(
            schema_description("env_secrets").unwrap(),
            "Store write-only environment secrets, inject them into shell commands and scrub them from tool output. Off by default in every build, including local and dev; opt in with OPENCODE_FLAGS=env_secrets or experimental.env_secrets: true."
        );
        assert_eq!(
            schema_description("model_speeds").unwrap(),
            "Offer a model's faster and slower service tiers (fast, flex…) as speeds of that model: one entry in the model picker with a speed selector, instead of a separate entry per tier such as gpt-5.5-fast."
        );
        assert_eq!(
            schema_description("mcp_apps").unwrap(),
            "Show MCP Apps (the io.modelcontextprotocol/ui extension) in the desktop app: the interactive view an MCP server attaches to a tool draws in a sandboxed frame under the call, and can call that server's tools with the session's permissions. Tools the server shows only to its app are hidden from the model. Defaults to on in local and dev builds and off in releases."
        );
        assert_eq!(
            schema_description("rich_media").unwrap(),
            "In the TUI, show videos inline, in a fullscreen viewer and in picture-in-picture, and attach videos to prompts. Defaults to on in local and dev builds and off in releases."
        );
        assert!(schema_description("opencode_api").unwrap().ends_with("unavailable in releases."));
        assert!(!schema_description("opencode_api").unwrap().contains("Defaults to"));
        assert_eq!(schema_description("google_ai_plan"), None);
        // 2.6.4: `codemode_wait` and `idle_compaction` are opt-in only and keep the registry's text; the other new flags
        // get the note; the removed ones have no key.
        assert_eq!(
            schema_description("codemode_wait").unwrap(),
            "Offer the wait tool for background jobs. Requires full Code Mode and explicit opt-in on every channel."
        );
        assert_eq!(
            schema_description("idle_compaction").unwrap(),
            "Prepare a summary for idle sessions with at least 200k input tokens before the prompt cache expires and use it on a cold resume. Off by default in every build."
        );
        assert_eq!(
            schema_description("no_project").unwrap(),
            "Start desktop sessions without choosing a project, each in its own persistent working directory. Defaults to on in local and dev builds and off in releases."
        );
        for key in [
            "codemode_agents",
            "compaction_jobs",
            "browser_stream_tunnel",
            "model_promotions",
            "session_asset",
            "subagent_join",
            "codemode_shell_timeout",
            "portkey",
            "bifrost",
            "sidebar_multi_select",
            "litellm_gateways",
        ] {
            assert!(schema_description(key).unwrap().ends_with(" Defaults to on in local and dev builds and off in releases."), "{key}");
        }
        // 2.6.7: `litellm_gateways` is an ordinary flag; `identity_status` has graduated.
        assert_eq!(
            schema_description("litellm_gateways").unwrap(),
            "Connect named LiteLLM gateways separately, each with its own browser sign-in and model catalog. Defaults to on in local and dev builds and off in releases."
        );
        for key in ["litellm", "identities", "mcp_skills", "identity_status"] {
            assert_eq!(schema_description(key), None, "{key}");
        }
        assert_eq!(schema_description("mcp_events"), None);
    }

    /// `ConfigFlag.ui`: what `GET /api/experimental/flag` reports.
    #[test]
    fn ui_flags() {
        assert_eq!(UI, ["full_codemode", "mcp_apps", "env_secrets", "sidebar_multi_select", "no_project"]);
        assert!(UI.iter().all(|k| REGISTRY.iter().any(|(r, _)| r == k)));
    }

    /// `flag.test.ts` (2.4.3), case by case.
    #[test]
    fn applies_build_defaults() {
        for (channel, on) in [("local", true), ("dev", true), ("beta", false), ("latest", false), ("my-branch", false), ("unknown", false)] {
            let api = State { enabled: on, source: Source::Default };
            assert_eq!(resolve(&[], channel, None), every_with(on, Source::Default, api), "{channel}");
        }
    }

    /// `flag.test.ts` "%s is opt-in only: on only when named in OPENCODE_FLAGS or experimental.%s" (2.6.4: `todo`,
    /// `codemode_wait`, `env_secrets`, `model_speeds` and `idle_compaction`).
    #[test]
    fn opt_in_only_flags_are_on_only_when_named() {
        assert_eq!(OPT_IN_ONLY, ["todo", "codemode_wait", "env_secrets", "model_speeds", "idle_compaction"]);
        for key in ["todo", "codemode_wait", "env_secrets", "model_speeds", "idle_compaction"] {
            assert_eq!(get(&[], "dev", Some("all"), key), (false, "default"), "{key}");
            assert_eq!(get(&[doc(json!({"all_flags": true}))], "dev", None, key), (false, "default"), "{key}");
            assert_eq!(get(&[], "latest", Some(key), key), (true, "env"), "{key}");
            assert_eq!(get(&[doc(json!({key: true}))], "latest", None, key), (true, "config"), "{key}");
        }
    }

    #[test]
    fn opencode_api_defaults_to_on_in_local_and_dev_builds_and_stays_unavailable_in_releases() {
        let resolve_api = |channel: &str, overrides: Option<&str>, experimental: Option<serde_json::Value>| {
            let entries: Vec<Entry> = experimental.map(doc).into_iter().collect();
            get(&entries, channel, overrides, "opencode_api")
        };
        assert_eq!(resolve_api("local", None, None), (true, "default"));
        assert_eq!(resolve_api("dev", None, None), (true, "default"));
        assert_eq!(resolve_api("dev", Some("all"), None), (true, "env"));
        assert_eq!(resolve_api("dev", Some("-opencode_api"), None), (false, "env"));
        assert_eq!(resolve_api("dev", None, Some(json!({"opencode_api": false}))), (false, "config"));
        for channel in ["beta", "latest", "my-branch", "unknown"] {
            assert_eq!(
                [
                    resolve_api(channel, None, None),
                    resolve_api(channel, Some("opencode_api"), None),
                    resolve_api(channel, None, Some(json!({"opencode_api": true})))
                ],
                [(false, "default"), (false, "default"), (false, "default")],
                "{channel}"
            );
        }
    }

    /// 2.5.1: `opencode_api` is the only local-only flag; `google_ai_plan` is gone, whatever the environment or
    /// config say (its sign-in no longer has a gate).
    #[test]
    fn opencode_api_is_the_only_local_only_flag() {
        assert_eq!(LOCAL_ONLY, ["opencode_api"]);
        let key = "google_ai_plan";
        assert_eq!(resolve_key(&[], "local", Some(key), key), None);
        assert_eq!(resolve_key(&[doc(json!({ key: true }))], "latest", Some("all"), key), None);
    }

    /// The flags 2.4.3 adds, 2.5.1's `model_promotions` and `mcp_apps`, 2.6.4's ordinary ones and 2.6.7's
    /// `litellm_gateways` are off in a release build unless named or turned on by a wildcard.
    #[test]
    fn the_ordinary_flags_since_2_4_3_are_off_in_releases() {
        for key in [
            "codemode_agents",
            "compaction_jobs",
            "browser_stream_tunnel",
            "model_promotions",
            "mcp_apps",
            "codemode_repl",
            "session_asset",
            "subagent_join",
            "codemode_shell_timeout",
            "portkey",
            "bifrost",
            "no_project",
            "sidebar_multi_select",
            "litellm_gateways",
        ] {
            assert_eq!(get(&[], "latest", None, key), (false, "default"), "{key}");
            assert_eq!(get(&[], "dev", None, key), (true, "default"), "{key}");
            assert_eq!(get(&[], "latest", Some(key), key), (true, "env"), "{key}");
            assert_eq!(get(&[doc(json!({ key: true }))], "latest", None, key), (true, "config"), "{key}");
        }
    }

    /// `flag.test.ts` "%s defaults to on in local and dev builds, off in releases, and follows overrides and
    /// wildcards" (2.5.1 adds `codemode_repl` and `mcp_apps`, 2.6.4 `subagent_join`).
    #[test]
    fn ordinary_flags_follow_build_defaults_overrides_and_wildcards() {
        for key in ["full_codemode", "codemode_repl", "sqlite_fts", "mcp_apps", "subagent_join"] {
            assert_eq!(get(&[], "local", None, key), (true, "default"));
            assert_eq!(get(&[], "dev", None, key), (true, "default"));
            assert_eq!(get(&[], "latest", None, key), (false, "default"));
            assert_eq!(get(&[], "latest", Some(key), key), (true, "env"));
            assert_eq!(get(&[doc(json!({ key: true }))], "latest", None, key), (true, "config"));
            assert_eq!(get(&[doc(json!({ key: false }))], "dev", None, key), (false, "config"));
            assert_eq!(get(&[], "dev", Some(&format!("-{key}")), key), (false, "env"));
            assert_eq!(get(&[doc(json!({ key: false }))], "latest", Some("all"), key), (true, "env"));
            assert_eq!(get(&[doc(json!({"all_flags": true}))], "latest", None, key), (true, "config"));
        }
    }

    #[test]
    fn config_overrides_the_default_and_opencode_flags_overrides_config() {
        let flags = resolve(&[doc(json!({"full_codemode": true, "machines": false}))], "dev", Some(" media_blob , -full_codemode,unknown_flag"));
        assert_eq!(
            ["full_codemode", "machines", "media_blob", "artifacts"].map(|k| (flags[k].enabled, flags[k].source)),
            [(false, Source::Env), (false, Source::Config), (true, Source::Env), (true, Source::Default)]
        );
    }

    #[test]
    fn reads_experimental_from_the_highest_priority_document_that_sets_it() {
        let shadowed = [doc(json!({"full_codemode": true})), doc(json!({"subagent_depth": 2})), empty_doc()];
        assert_eq!(get(&shadowed, "latest", None, "full_codemode"), (false, "default"));
        // A document with an empty `experimental` block counts as setting it.
        let shadowed = [doc(json!({"full_codemode": true})), doc(json!({}))];
        assert_eq!(get(&shadowed, "latest", None, "full_codemode"), (false, "default"));
    }

    #[test]
    fn opencode_flags_all_turns_every_flag_on_and_a_minus_key_still_wins() {
        let entries = [doc(json!({"media_blob": false}))];
        assert_eq!(resolve(&entries, "latest", Some("all")), every(true, Source::Env));
        assert_eq!(resolve(&[], "latest", Some(" -media_blob , all, ")), with(every(true, Source::Env), "media_blob", false, Source::Env));
        assert_eq!(resolve(&entries, "latest", Some("-all")), resolve(&entries, "latest", None));
    }

    #[test]
    fn all_flags_turns_every_flag_on_below_opencode_flags_and_a_per_flag_setting() {
        let entries = [doc(json!({"all_flags": true, "media_blob": false}))];
        let expected = with(with(every(true, Source::Config), "media_blob", false, Source::Config), "artifacts", false, Source::Env);
        assert_eq!(resolve(&entries, "latest", Some("-artifacts")), expected);
    }

    #[test]
    fn all_flags_false_is_not_a_kill_switch_and_all_flags_in_opencode_flags_does_nothing() {
        let api = State { enabled: true, source: Source::Default };
        assert_eq!(resolve(&[doc(json!({"all_flags": false}))], "dev", None), every_with(true, Source::Default, api));
        assert_eq!(resolve(&[], "latest", Some("all_flags")), resolve(&[], "latest", None));
    }

    #[test]
    fn a_global_all_flags_survives_a_project_block_and_a_project_all_flags_false_stops_it() {
        let global = doc(json!({"all_flags": true}));
        assert_eq!(
            resolve(&[global.clone(), doc(json!({"subagent_depth": 2, "full_codemode": false}))], "latest", None),
            with(every(true, Source::Config), "full_codemode", false, Source::Config)
        );
        assert_eq!(resolve(&[global, doc(json!({"all_flags": false}))], "latest", None), every(false, Source::Default));
    }

    /// 2.4.1 turns MCP Events on for everyone: `mcp_events` is no flag at all, whatever the environment or config say.
    #[test]
    fn mcp_events_is_no_longer_a_flag() {
        let key = "mcp_events";
        assert_eq!(resolve_key(&[], "dev", Some(key), key), None);
        assert_eq!(resolve_key(&[doc(json!({ key: true }))], "latest", Some("all"), key), None);
        assert!(!resolve(&[doc(json!({ key: true }))], "latest", Some(key)).contains_key(key));
        assert_eq!(resolve_key(&[], "latest", Some("todo"), "todo"), Some(resolve(&[], "latest", Some("todo"))["todo"]));
    }
}
