//! Agents (`core/src/agent.ts`, `core/src/plugin/agent.ts`, `core/src/plugin/plan.ts`).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use oc_schema::types::{Effect, ModelRef, PermissionRule, Ruleset};

pub const DEFAULT_ID: &str = "build";
pub const PROMPT_EXPLORE: &str = include_str!("../../../assets/prompt/agent/explore.txt");
pub const PROMPT_TITLE: &str = include_str!("../../../assets/prompt/agent/title.txt");
pub const PROMPT_SUMMARY: &str = include_str!("../../../assets/prompt/agent/summary.txt");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Subagent,
    Primary,
    All,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub settings: Map<String, Value>,
    pub headers: Map<String, Value>,
    pub body: Map<String, Value>,
}

/// `Agent.Info`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    pub request: Request,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// 2.4.3: added to the default prompt while the agent is selected, without replacing it like `system`
    /// (the `core/agent` instruction source, [`crate::instructions::agent_source`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Instructions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub mode: Mode,
    pub hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u32>,
    pub permissions: Ruleset,
}

/// `Agent.Info.instructions`: a string is introduced as this agent's instructions, and core says when they stop
/// applying; `{selected, unselected}` sends both texts exactly as written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Instructions {
    Text(String),
    Texts { selected: String, unselected: String },
}

fn rule(action: &str, resource: &str, effect: Effect) -> PermissionRule {
    PermissionRule { action: action.into(), resource: resource.into(), effect }
}

impl Agent {
    /// `Info.default(id)`
    pub fn default_for(id: &str) -> Agent {
        Agent {
            id: id.into(),
            name: id.into(),
            model: None,
            request: Request::default(),
            system: None,
            instructions: None,
            description: None,
            mode: Mode::Primary,
            hidden: false,
            color: None,
            steps: None,
            permissions: vec![
                rule("*", "*", Effect::Allow),
                rule("read", "*.env", Effect::Ask),
                rule("read", "*.env.*", Effect::Ask),
                rule("read", "*.env.example", Effect::Allow),
            ],
        }
    }

    pub fn selectable(&self) -> bool {
        self.mode != Mode::Subagent && !self.hidden
    }
}

/// Loads the agents of the location at a directory into the [`LocationAgents`] of the app.
pub type AgentsLoader =
    std::sync::Arc<dyn Fn(String) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// The agents of every location in use (`Agent.Service` is a location's own), so that what a session may do comes from
/// the config of its own project, whatever other projects the server works in at the same time.
pub struct LocationAgents {
    /// For an app nothing loads locations for.
    builtin: Agents,
    locations: std::collections::HashMap<String, Agents>,
    loader: Option<AgentsLoader>,
}

impl LocationAgents {
    pub fn new(builtin: Agents) -> Self {
        LocationAgents { builtin, locations: Default::default(), loader: None }
    }

    pub fn set_loader(&mut self, loader: AgentsLoader) {
        self.loader = Some(loader);
    }

    pub fn set(&mut self, directory: &str, agents: Agents) {
        self.locations.insert(crate::location::canonical_directory(directory), agents);
    }

    /// The agents of the location at `directory`. `None` until they are loaded: never another location's or the
    /// built-in ones, whose rules may allow what its don't.
    pub fn at(&self, directory: &str) -> Option<&Agents> {
        match self.locations.get(&crate::location::canonical_directory(directory)) {
            None if self.loader.is_none() => Some(&self.builtin),
            found => found,
        }
    }

    /// The loader, when the agents at `directory` still have to be loaded.
    pub fn missing(&self, directory: &str) -> Option<AgentsLoader> {
        if self.at(directory).is_some() { None } else { self.loader.clone() }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Agents {
    pub items: IndexMap<String, Agent>,
    pub default: Option<String>,
}

pub fn plan_dir(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".opencode").join("plan")
}

impl Agents {
    pub fn update(&mut self, id: &str, f: impl FnOnce(&mut Agent)) {
        let entry = self.items.entry(id.to_string()).or_insert_with(|| Agent::default_for(id));
        f(entry);
    }

    /// Built-in agents (AgentPlugin then PlanPlugin order), as without `full_codemode`.
    pub fn builtin(home: &std::path::Path) -> Agents {
        Agents::builtin_with(home, false)
    }

    /// Built-in agents. With `full_codemode`, where scripts reach files and the web through the same policy, explore
    /// may run `execute`; without it explore keeps its direct tools (2.6.4, #69849).
    pub fn builtin_with(home: &std::path::Path, full_codemode: bool) -> Agents {
        use Effect::*;
        let mut a = Agents::default();
        a.update(DEFAULT_ID, |i| {
            i.name = "Build".into();
            i.description = Some("The default agent. Executes tools based on configured permissions.".into());
            i.mode = Mode::Primary;
            i.permissions.push(rule("question", "*", Allow));
        });
        a.update("general", |i| {
            i.name = "General".into();
            i.description = Some("General-purpose agent for researching complex questions and executing multi-step tasks. Use this agent to execute multiple units of work in parallel.".into());
            i.mode = Mode::Subagent;
            // Two levels of subagents, general's included (2.6.4, #70264).
            i.permissions.push(rule("question", "*", Deny));
        });
        a.update("explore", |i| {
            i.name = "Explore".into();
            i.description = Some("Read-only search agent for broad searches, when an answer means looking across many files, directories, or naming conventions and you only need the conclusion, not the file contents. It works from excerpts rather than whole files, so it finds code but doesn't review or audit it.".into());
            i.system = Some(PROMPT_EXPLORE.into());
            i.mode = Mode::Subagent;
            i.permissions.extend([
                rule("*", "*", Deny),
                rule("shell", "*", Allow),
                rule("grep", "*", Allow),
                rule("glob", "*", Allow),
                rule("webfetch", "*", Allow),
                rule("websearch", "*", Allow),
                rule("read", "*", Allow),
                rule("read", "*.env", Ask),
                rule("read", "*.env.*", Ask),
                rule("read", "*.env.example", Allow),
                rule("subagent", "*", Deny),
                rule("external_directory", "*", Allow),
            ]);
            if full_codemode {
                i.permissions.push(rule("execute", "*", Allow));
            }
        });
        a.update("compaction", |i| {
            i.name = "Compaction".into();
            i.mode = Mode::Primary;
            i.hidden = true;
        });
        a.update("title", |i| {
            i.name = "Title".into();
            i.mode = Mode::Primary;
            i.hidden = true;
            i.system = Some(PROMPT_TITLE.into());
            i.permissions.push(rule("*", "*", Deny));
        });
        a.update("summary", |i| {
            i.name = "Summary".into();
            i.mode = Mode::Primary;
            i.hidden = true;
            i.system = Some(PROMPT_SUMMARY.into());
            i.permissions.push(rule("*", "*", Deny));
        });
        let plan = plan_dir(home);
        a.update("plan", |i| {
            i.name = "Plan".into();
            i.description = Some("Read-only agent for exploring the codebase and planning work before implementation.".into());
            i.mode = Mode::Primary;
            i.instructions = Some(Instructions::Texts { selected: plan_selected(home), unselected: PLAN_UNSELECTED.into() });
            i.permissions.extend([
                rule("question", "*", Allow),
                rule("edit", "*", Deny),
                rule("edit", &format!("{}/*", plan.display()), Allow),
            ]);
        });
        a
    }

    /// Default agent id (`default_agent` if selectable, else build if selectable, else first selectable).
    pub fn default_id(&self) -> Option<String> {
        let ok = |id: &str| self.items.get(id).is_some_and(Agent::selectable);
        if let Some(d) = self.default.as_deref().filter(|d| ok(d)) {
            return Some(d.into());
        }
        if ok(DEFAULT_ID) {
            return Some(DEFAULT_ID.into());
        }
        self.items.values().find(|a| a.selectable()).map(|a| a.id.clone())
    }

    pub fn select(&self, id: Option<&str>) -> Option<&Agent> {
        match id {
            Some(id) => self.items.get(id),
            None => self.items.get(&self.default_id().unwrap_or_else(|| DEFAULT_ID.into())),
        }
    }

    /// `list()` puts the default first.
    pub fn list(&self) -> Vec<&Agent> {
        let d = self.default_id();
        let mut out: Vec<&Agent> = self.items.values().collect();
        if let Some(d) = d {
            if let Some(pos) = out.iter().position(|a| a.id == d) {
                let item = out.remove(pos);
                out.insert(0, item);
            }
        }
        out
    }
}

/// 2.4.3 `plugin/plan.ts`: Plan mode is the plan agent's instructions, not synthetic reminder messages.
pub const PLAN_SELECTED: &str = "You are in Plan mode. Discuss the plan with the user directly in the conversation. Do not create or update plan files unless the user explicitly asks you to; when they do, write them only in:\n${directory}\n\nDo not modify any other files or ask a subagent to do so.\n\nYou remain in Plan mode until the user switches agents. If the user asks you to implement changes, do not do so. Tell them they need to switch agents.";
pub const PLAN_UNSELECTED: &str = "You are no longer the Plan agent, so you are NO LONGER in Plan mode. The previous Plan restrictions no longer apply. Any Plan mode instructions from earlier in this conversation are no longer active.";

pub fn plan_selected(home: &std::path::Path) -> String {
    PLAN_SELECTED.replace("${directory}", &plan_dir(home).display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A location never gets the agents of another one, nor the built-in ones once locations are loaded.
    #[test]
    fn each_location_has_its_own_agents() {
        let builtin = Agents::builtin(std::path::Path::new("/home/locations"));
        let mut agents = LocationAgents::new(builtin.clone());
        let with_default = |name: &str| Agents { default: Some(name.into()), ..builtin.clone() };
        assert!(agents.at("/work/a").is_some() && agents.missing("/work/a").is_none());
        agents.set_loader(std::sync::Arc::new(|_| Box::pin(async { Ok(()) })));
        assert!(agents.at("/work/a").is_none() && agents.missing("/work/a").is_some());
        agents.set("/work/a", with_default("plan"));
        agents.set("/work/b/", with_default("general"));
        assert_eq!(agents.at("/work/a/").unwrap().default.as_deref(), Some("plan"));
        assert_eq!(agents.at("/work/b").unwrap().default.as_deref(), Some("general"));
        assert!(agents.missing("/work/b").is_none());
        assert!(agents.at("/work/c").is_none());
    }

    /// plan.test.ts "gives the plan agent its own enter and leave texts without replacing its prompt" (2.4.3, #63669).
    #[test]
    fn plan_mode_is_the_plan_agents_instructions() {
        let home = std::path::Path::new("/home/plan-test");
        let agents = Agents::builtin(home);
        let plan = &agents.items["plan"];
        assert_eq!(plan.system, None);
        let Some(Instructions::Texts { selected, unselected }) = &plan.instructions else { panic!("{:?}", plan.instructions) };
        assert!(selected.starts_with("You are in Plan mode"));
        assert!(selected.contains("Do not create or update plan files unless the user explicitly asks you to"));
        assert!(selected.contains(&plan_dir(home).display().to_string()));
        assert!(selected.contains("Do not modify any other files"));
        assert!(unselected.contains("You are no longer the Plan agent, so you are NO LONGER in Plan mode"));
        // Visible in the agent list, after `system`.
        let value = serde_json::to_value(plan).unwrap();
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["id", "name", "request", "instructions", "description", "mode", "hidden", "permissions"]);
        assert_eq!(serde_json::from_value::<Agent>(value).unwrap(), *plan);
        assert!(serde_json::to_value(&agents.items["build"]).unwrap().get("instructions").is_none());
    }
}
