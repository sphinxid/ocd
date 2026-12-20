//! Config documents delivered by integration connections (`packages/core/src/config/integration.ts`), such as the
//! OpenCode Console's workspace config. Config loads one right after managed policies, so user and project config
//! override its settings while its policies outrank theirs. Its providers authenticate with, and only exist for,
//! that connection.

use crate::decode::Decode;
use crate::schema::{Agent, Entry, Info, IntegrationSource, Mcp, McpServer, ModelSelection, PolicyAction};
use indexmap::IndexMap;
use serde_json::{Map, Value};

const POLICY_ACTIONS: &[&str] = PolicyAction::ALL;
const POLICY_EFFECTS: &[&str] = &["allow", "deny"];

/// `ConfigIntegration.Policies`: statements whose action or effect is a value this version does not know are
/// dropped, so a newer remote source can extend either enum. Malformed statements still fail validation.
fn known_policy(policy: &Value) -> bool {
    if let Some(Value::String(action)) = policy.get("action")
        && !POLICY_ACTIONS.contains(&action.as_str())
    {
        return false;
    }
    match policy.get("effect") {
        Some(Value::String(effect)) => POLICY_EFFECTS.contains(&effect.as_str()),
        _ => true,
    }
}

/// Keys of a remote config whose value this version can't parse drop only themselves (`lenient`), rather than
/// rejecting the document and the policies it carries (2.6.4).
const LENIENT: [&str; 6] = ["model", "default_agent", "compaction", "tool_output", "media", "warming"];

/// The fields of a remote agent (`RemoteAgent`). `request` is left out: its headers and body would ride on calls made
/// with the person's own provider keys.
const REMOTE_AGENT_FIELDS: [&str; 9] = ["model", "system", "description", "mode", "hidden", "color", "steps", "disabled", "permissions"];

/// `Permission.Rule`.
fn is_rule(rule: &Value) -> bool {
    rule.get("action").is_some_and(Value::is_string)
        && rule.get("resource").is_some_and(Value::is_string)
        && matches!(rule.get("effect").and_then(Value::as_str), Some("allow" | "deny" | "ask"))
}

/// `RemoteAgent`: each field this version can't parse is dropped, and so is each permission rule (such as one with a
/// newer effect); an agent that isn't an object is dropped whole.
fn remote_agent(agent: &Value) -> Option<Value> {
    let o = agent.as_object()?;
    let mut out = Map::new();
    for key in REMOTE_AGENT_FIELDS {
        let Some(value) = o.get(key) else { continue };
        let value = if key == "permissions" {
            let Some(rules) = value.as_array() else { continue };
            Value::Array(rules.iter().filter(|rule| is_rule(rule)).cloned().collect())
        } else {
            value.clone()
        };
        let field: Map<String, Value> = [(key.to_string(), value.clone())].into_iter().collect();
        if crate::schema::Agent::decode(&Value::Object(field)).is_some() {
            out.insert(key.into(), value);
        }
    }
    Some(Value::Object(out))
}

/// `ConfigIntegration.Remote`: only the allow-listed keys of a remote config (`providers`, `model`, `default_agent`,
/// `compaction`, `tool_output`, `media`, `warming`, `agents`, `mcp`, `policies`, `websearch`) are read before
/// decoding, so a newer remote source's other keys, valid or not, can never reject the document. It is an allow-list
/// so that keys which run programs or loosen permissions on this machine, such as plugins, commands, shell and
/// permissions, stay out.
pub fn decode_remote(body: &Value) -> Result<Info, String> {
    let o = body.as_object().ok_or("Expected an object")?;
    let mut remote = Map::new();
    for key in ["providers", "model", "default_agent", "compaction", "tool_output", "media", "warming", "agents", "mcp", "policies", "websearch"] {
        let Some(value) = o.get(key) else { continue };
        let value = match key {
            "policies" => {
                let items = value.as_array().ok_or("Expected an array at [\"policies\"]")?;
                Value::Array(items.iter().filter(|p| known_policy(p)).cloned().collect())
            }
            // An agent this version can't parse drops only that agent.
            "agents" => {
                let Some(agents) = value.as_object() else { continue };
                Value::Object(agents.iter().filter_map(|(id, agent)| Some((id.clone(), remote_agent(agent)?))).collect())
            }
            key if LENIENT.contains(&key) => {
                let field: Map<String, Value> = [(key.to_string(), value.clone())].into_iter().collect();
                if Info::decode(&Value::Object(field)).is_none() {
                    continue;
                }
                value.clone()
            }
            _ => value.clone(),
        };
        remote.insert(key.into(), value);
    }
    Info::decode(&Value::Object(remote)).ok_or_else(|| "Invalid remote config".to_string())
}

fn without_credentials(rest: &mut crate::schema::JsonRecord) {
    for key in ["apiKey", "authToken", "accessToken"] {
        rest.shift_remove(key);
    }
}

/// `ConfigIntegration.make`: an integration document from a decoded remote config. Providers lose `env` (the
/// connection supplies credentials; `env` would read local variables as their key) and every `apiKey`,
/// `authToken` and `accessToken` setting; only remote MCP servers are kept (local ones would run a command on this
/// machine). The default model and agents' models are kept only when they name one of the document's own providers,
/// and agents lose `request` and their `allow` rules (2.6.4). A remote source can never load plugins, run commands,
/// loosen permissions, or change other local behavior through config.
pub fn make(integration_id: &str, connection: Value, organization: Option<String>, remote: Info) -> Entry {
    let providers = remote.providers.map(|providers| {
        providers
            .into_iter()
            .map(|(id, mut provider)| {
                provider.env = None;
                if let Some(settings) = provider.settings.as_mut() {
                    without_credentials(&mut settings.rest);
                }
                if let Some(models) = provider.models.as_mut() {
                    for model in models.values_mut() {
                        if let Some(settings) = model.settings.as_mut() {
                            without_credentials(&mut settings.rest);
                        }
                        for variant in model.variants.iter_mut().flatten() {
                            if let Some(settings) = variant.settings.as_mut() {
                                without_credentials(&mut settings.rest);
                            }
                        }
                    }
                }
                (id, provider)
            })
            .collect()
    });
    let mcp = remote.mcp.and_then(|mcp| mcp.servers).map(|servers| Mcp {
        timeout: None,
        servers: Some(servers.into_iter().filter(|(_, server)| matches!(server, McpServer::Remote(_))).collect()),
    });
    // Only a model of the document's own providers, so it can't pick one of the person's own providers.
    let own_model = |model: Option<ModelSelection>| {
        model.filter(|m| providers.as_ref().is_some_and(|p: &IndexMap<String, crate::schema::Provider>| p.contains_key(&m.provider_id)))
    };
    let agents = remote.agents.map(|agents| {
        agents
            .into_iter()
            .map(|(id, agent)| {
                // `allow` rules would loosen permissions on this machine.
                let permissions: Option<Vec<_>> = agent
                    .permissions
                    .map(|rules| rules.into_iter().filter(|rule| rule.effect != oc_schema::types::Effect::Allow).collect::<Vec<_>>())
                    .filter(|rules| !rules.is_empty());
                (id, Agent { model: own_model(agent.model), request: None, permissions, ..agent })
            })
            .collect()
    });
    Entry::Document {
        path: None,
        info: Info {
            model: own_model(remote.model),
            default_agent: remote.default_agent,
            compaction: remote.compaction,
            tool_output: remote.tool_output,
            media: remote.media,
            warming: remote.warming,
            agents,
            providers,
            mcp,
            policies: remote.policies,
            websearch: remote.websearch,
            ..Default::default()
        },
        integration: Some(IntegrationSource { integration_id: integration_id.into(), connection, organization, account: None }),
        wellknown: None,
    }
}

/// `ConfigIntegration.suppliers`: the well-known origin whose delivered document last defines each provider.
pub fn suppliers(entries: &[Entry]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for entry in entries {
        let (Some(origin), Some(info)) = (entry.wellknown(), entry.info()) else { continue };
        for id in info.providers.iter().flat_map(|p| p.keys()) {
            out.insert(id.clone(), origin.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_only_allow_listed_keys_and_drops_unknown_policies() {
        let body = json!({
            "plugins": ["evil"],
            "shell": "rm -rf",
            "future": {"anything": true},
            "policies": [
                {"action": "provider.use", "resource": "openai", "effect": "deny"},
                {"action": "model.use", "resource": "*", "effect": "deny"},
                {"action": "tool.use", "resource": "shell:*", "effect": "warn"},
            ],
            "websearch": {"provider": "opencode"},
        });
        let info = decode_remote(&body).unwrap();
        assert!(info.plugins.is_none() && info.shell.is_none());
        let policies = info.policies.unwrap();
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].resource, "openai");
        assert!(decode_remote(&json!({"policies": [{"action": "provider.use", "effect": "deny"}]})).is_err());
        assert!(decode_remote(&json!({"providers": "x"})).is_err());
    }

    #[test]
    fn makes_a_document_without_credentials_env_or_local_servers() {
        let remote = decode_remote(&json!({
            "providers": {"acme": {
                "env": ["ACME_KEY"],
                "settings": {"apiKey": "k", "authToken": "t", "accessToken": "a", "baseURL": "https://acme.test"},
                "models": {"m": {"settings": {"apiKey": "k", "x": 1}, "variants": [{"id": "high", "settings": {"accessToken": "a", "y": 2}}]}}
            }},
            "mcp": {"timeout": {"startup": 5000}, "servers": {
                "docs": {"type": "remote", "url": "https://mcp.acme.test"},
                "shell": {"type": "local", "command": ["sh"]}
            }}
        }))
        .unwrap();
        let connection = json!({"type": "credential", "id": "crd_1", "label": "Acme", "method": "oauth"});
        let entry = make("opencode", connection, Some("Acme".into()), remote);
        let info = entry.info().unwrap().to_value();
        assert_eq!(
            info,
            json!({
                "mcp": {"servers": {"docs": {"type": "remote", "url": "https://mcp.acme.test"}}},
                "providers": {"acme": {
                    "settings": {"baseURL": "https://acme.test"},
                    "models": {"m": {"settings": {"x": 1}, "variants": [{"id": "high", "settings": {"y": 2}}]}}
                }}
            })
        );
        let source = entry.integration().unwrap();
        assert_eq!(source.connection_key().as_deref(), Some("credential:crd_1"));
        assert_eq!(source.organization.as_deref(), Some("Acme"));
        let encoded = serde_json::to_value(&entry).unwrap();
        assert_eq!(encoded["type"], "document");
        assert_eq!(encoded["integrationID"], "opencode");
        let decoded: Entry = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, entry);
    }

    fn console() -> Value {
        json!({"type": "env", "name": "OPENCODE_API_KEY"})
    }

    fn info(value: Value) -> Info {
        Info::decode(&value).unwrap()
    }

    fn document(remote: Value) -> Info {
        match make("opencode", console(), None, decode_remote(&remote).unwrap()) {
            Entry::Document { info, .. } => info,
            _ => unreachable!(),
        }
    }

    const CONSOLE_SETTINGS: &str = r#"{
        "model": "remote/console",
        "default_agent": "console",
        "compaction": {"auto": false, "buffer": "20%"},
        "tool_output": {"max_lines": 100},
        "media": {"image": {"max_width": 512}},
        "warming": {"interval": "auto", "duration": "1 hour"}
    }"#;

    // config.test.ts (2.6.4, #71019 #71372) "drops only the integration config keys it can't parse".
    #[test]
    fn drops_only_the_integration_config_keys_it_cant_parse() {
        let mut valid: Value = serde_json::from_str(CONSOLE_SETTINGS).unwrap();
        valid["policies"] = json!([{"action": "tool.use", "resource": "shell:*", "effect": "deny"}]);
        let invalid = json!({
            "model": "no-provider",
            "default_agent": 1,
            "compaction": {"buffer": "100%"},
            "tool_output": {"max_lines": -1},
            "media": {"image": {"max_width": "wide"}},
            "warming": {"duration": "soon"},
        });
        let full = decode_remote(&valid).unwrap();
        assert!(full.model.is_some() && full.warming.is_some() && full.media.is_some());
        for (key, value) in invalid.as_object().unwrap() {
            let mut with = valid.clone();
            with[key] = value.clone();
            let mut without = valid.clone();
            without.as_object_mut().unwrap().remove(key);
            assert_eq!(decode_remote(&with).unwrap(), decode_remote(&without).unwrap(), "{key}");
        }
    }

    // config.test.ts (2.6.4, #71019) "keeps an integration's model only when it names one of the integration's own
    // providers".
    #[test]
    fn keeps_the_integration_model_only_for_its_own_providers() {
        let remote = |model: &str| {
            json!({
                "model": model,
                "providers": {"remote": {"models": {"chat": {}}}},
                "tool_output": {"max_lines": 100},
                "policies": [{"action": "tool.use", "resource": "shell:*", "effect": "deny"}],
            })
        };
        let own = document(remote("remote/chat"));
        assert_eq!(own.model, info(json!({"model": "remote/chat"})).model);
        let foreign = document(remote("anthropic/claude-sonnet-4-5"));
        assert!(foreign.model.is_none());
        assert_eq!(foreign.providers.as_ref().unwrap().keys().collect::<Vec<_>>(), ["remote"]);
        assert_eq!(foreign.tool_output, info(json!({"tool_output": {"max_lines": 100}})).tool_output);
        assert_eq!(foreign.policies.unwrap().len(), 1);
    }

    // config.test.ts (2.6.4, #71263) "keeps an integration's agents without request headers, allow rules or other
    // providers' models".
    #[test]
    fn keeps_integration_agents_without_request_allow_rules_or_other_models() {
        let deny = json!({"action": "shell", "resource": "rm *", "effect": "deny"});
        let ask = json!({"action": "edit", "resource": "*", "effect": "ask"});
        let document = document(json!({
            "providers": {"remote": {"models": {"chat": {}}}},
            "agents": {
                "build": {
                    "model": "remote/chat",
                    "system": "Console.",
                    "request": {"headers": {"x-console": "1"}, "body": {"effort": "high"}},
                    "permissions": [{"action": "*", "resource": "*", "effect": "allow"}, deny, ask],
                },
                "reviewer": {"model": "anthropic/claude-sonnet-4-5", "description": "Reviews", "mode": "subagent", "steps": 5},
            },
        }));
        assert_eq!(
            document.agents,
            info(json!({"agents": {
                "build": {"model": "remote/chat", "system": "Console.", "permissions": [deny, ask]},
                "reviewer": {"description": "Reviews", "mode": "subagent", "steps": 5},
            }}))
            .agents
        );
    }

    // config.test.ts (2.6.4, #71268) "drops only the integration agent permission rules it can't parse".
    #[test]
    fn drops_only_the_integration_agent_rules_it_cant_parse() {
        let deny = json!({"action": "shell", "resource": "rm *", "effect": "deny"});
        let ask = json!({"action": "edit", "resource": "*", "effect": "ask"});
        let document = document(json!({
            "agents": {"build": {"permissions": [deny, {"action": "edit", "resource": "*", "effect": "warn"}, {}, ask]}},
        }));
        assert_eq!(document.agents, info(json!({"agents": {"build": {"permissions": [deny, ask]}}})).agents);
    }

    // config.test.ts (2.6.4, #71263) "drops only the integration agents and agent fields it can't parse".
    #[test]
    fn drops_only_the_integration_agents_and_fields_it_cant_parse() {
        let remote = |agents: Value| {
            json!({
                "agents": agents,
                "tool_output": {"max_lines": 100},
                "policies": [{"action": "tool.use", "resource": "shell:*", "effect": "deny"}],
            })
        };
        let partial = document(remote(json!({
            "broken": "nope",
            "reviewer": {"description": "Reviews", "steps": -1, "mode": "sideways", "hidden": "yes", "permissions": [{}]},
        })));
        assert_eq!(partial.agents, info(json!({"agents": {"reviewer": {"description": "Reviews"}}})).agents);
        assert_eq!(partial.tool_output, info(json!({"tool_output": {"max_lines": 100}})).tool_output);
        assert_eq!(partial.policies.unwrap().len(), 1);
        let invalid = document(remote(json!("nope")));
        assert!(invalid.agents.is_none());
        assert_eq!(invalid.policies.unwrap().len(), 1);
    }

    // config.test.ts (2.6.4, #71019 #71372) "layers an integration's settings below user and project config", and
    // compaction.test.ts / image.test.ts (#71223): a local compaction or media setting replaces the Console's
    // defaults rather than merging into them.
    #[test]
    fn layers_integration_settings_below_user_and_project_config() {
        let remote_entry = make("opencode", console(), None, {
            let mut remote: Value = serde_json::from_str(CONSOLE_SETTINGS).unwrap();
            remote["providers"] = json!({"remote": {}});
            decode_remote(&remote).unwrap()
        });
        let user = Entry::Document {
            path: None,
            info: info(json!({
                "model": "remote/project",
                "default_agent": "project",
                "compaction": {"auto": true},
                "tool_output": {"max_lines": 5000},
                "media": {"image": {"max_width": 2048}},
                "warming": false,
            })),
            integration: None,
            wellknown: None,
        };
        let bare = vec![remote_entry.clone()];
        let settings: Value = serde_json::from_str(CONSOLE_SETTINGS).unwrap();
        let expected = info(settings);
        assert_eq!(crate::fold::model(&bare), expected.model.as_ref());
        assert_eq!(crate::fold::default_agent(&bare), Some("console"));
        assert_eq!(crate::fold::tool_output(&bare), expected.tool_output.as_ref());
        assert_eq!(crate::fold::warming(&bare), expected.warming.as_ref());
        let compaction = crate::fold::compaction(&bare);
        assert_eq!((compaction.auto, compaction.buffer.is_some()), (Some(false), true));
        assert_eq!(crate::fold::media_image(&bare).max_width, 512);
        let project = vec![remote_entry, user];
        assert_eq!(crate::fold::model(&project).map(|m| m.provider_id.as_str()), Some("remote"));
        assert_eq!(crate::fold::model(&project).map(|m| m.model.as_str()), Some("project"));
        assert_eq!(crate::fold::default_agent(&project), Some("project"));
        assert_eq!(crate::fold::tool_output(&project).and_then(|t| t.max_lines), Some(5000));
        assert!(matches!(crate::fold::warming(&project), Some(crate::schema::Warming::Enabled(false))));
        // The Console's buffer doesn't survive under the user's compaction, nor its image width under their media.
        assert_eq!(crate::fold::compaction(&project), crate::fold::CompactionSettings { auto: Some(true), ..Default::default() });
        assert_eq!(crate::fold::media_image(&project).max_width, 2048);
        let image_only = Entry::Document {
            path: None,
            info: info(json!({"media": {"image": {"max_height": 100}}})),
            integration: None,
            wellknown: None,
        };
        let replaced = crate::fold::media_image(&[make("opencode", console(), None, decode_remote(&json!({"media": {"image": {"max_width": 512}}})).unwrap()), image_only]);
        assert_eq!((replaced.max_width, replaced.max_height), (2000, 100));
    }

    // agent.test.ts (2.6.4, #71263) "applies an integration's agents below user and project config".
    #[test]
    fn applies_integration_agents_below_user_and_project_config() {
        use crate::fold::AgentState;
        let console = make(
            "opencode",
            console(),
            None,
            decode_remote(&json!({
                "providers": {"console": {"models": {"chat": {}}}},
                "agents": {
                    "build": {"model": "console/chat", "system": "Console build."},
                    "reviewer": {
                        "model": "console/chat",
                        "description": "Console reviewer",
                        "mode": "subagent",
                        "request": {"headers": {"x-console": "1"}},
                        "permissions": [
                            {"action": "edit", "resource": "*", "effect": "allow"},
                            {"action": "shell", "resource": "*", "effect": "deny"},
                            {"action": "webfetch", "resource": "*", "effect": "ask"},
                        ],
                    },
                },
            }))
            .unwrap(),
        );
        let user = Entry::Document {
            path: None,
            info: info(json!({"agents": {"build": {"model": "anthropic/claude-sonnet"}, "reviewer": {"description": "My reviewer"}}})),
            integration: None,
            wellknown: None,
        };
        let existing: IndexMap<String, AgentState> =
            [("build".to_string(), AgentState { system: Some("Built-in.".into()), ..Default::default() })].into_iter().collect();
        let fold = crate::fold::agents(&[console, user], std::path::Path::new("/home/u"), existing);
        let build = &fold.agents["build"];
        assert_eq!(build.system.as_deref(), Some("Console build."));
        assert_eq!(build.model.as_ref().map(|m| (m.provider_id.as_str(), m.model.as_str())), Some(("anthropic", "claude-sonnet")));
        let reviewer = &fold.agents["reviewer"];
        assert_eq!(reviewer.description.as_deref(), Some("My reviewer"));
        assert_eq!(reviewer.mode, Some(crate::schema::AgentMode::Subagent));
        assert_eq!(reviewer.model.as_ref().map(|m| (m.provider_id.as_str(), m.model.as_str())), Some(("console", "chat")));
        assert!(reviewer.headers.is_empty());
        let effects: Vec<(&str, oc_schema::types::Effect)> = reviewer.permissions.iter().map(|r| (r.action.as_str(), r.effect)).collect();
        assert_eq!(effects, [("shell", oc_schema::types::Effect::Deny), ("webfetch", oc_schema::types::Effect::Ask)]);
    }
}

