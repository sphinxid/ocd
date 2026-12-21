//! `/connect` (`component/dialog-integration.tsx`, `use-connected.tsx`): the integration list, the
//! account manager (switch, rename, delete), method choice, the sign-in forms, API keys, browser and
//! device OAuth, pasted authorization codes, external credential sources and login commands.
//!
//! Upstream chains these steps as promises around `dialog.replace`; here each step is a dialog with
//! purpose `integration` whose `data.flow` names a [`Live`] entry. A step whose dialog leaves the
//! stack (closed, cleared or replaced by anything else) is cleaned up like upstream's `onCleanup`:
//! a form stops, an unsettled sign-in attempt is cancelled.

use super::{App, Toast};
use crate::ui::choice::ChoiceField;
use crate::ui::dialog::{Action, Body, DIALOG_INSET, Dialog, Footer, FooterItem, Opt, Outcome, PromptDialog, Select, Size, TextDialog};
use crate::ui::form;
use crate::ui::text::{SLine, Seg, Wrap, fg, seg, wrap};
use crate::util::locale;
use serde_json::{Map, Value, json};

/// `INTEGRATION_PRIORITY`: the "Popular" integrations, in this order.
const PRIORITY: [&str; 8] = ["opencode", "opencode-go", "google-ai-plan", "openai", "anthropic", "claude-agent", "github-copilot", "google"];
/// `signInDefaults`: the model (and variant) a sign-in selects right away instead of listing the models.
const SIGN_IN_DEFAULTS: [(&str, &str, &str); 1] = [("google-ai-plan", "gemini-4-hydrogen", "high")];
/// Device-flow codes such as "R283-GOUEO"; when present they are copied instead of the URL.
const OAUTH_CODE: &str = r"[A-Z0-9]{4}-[A-Z0-9]{4,5}";
const PURPOSE: &str = "integration";

fn priority(id: &str) -> usize {
    PRIORITY.iter().position(|p| *p == id).unwrap_or(99)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("")
}

fn is_mcp(i: &Value) -> bool {
    i.pointer("/metadata/source").and_then(|x| x.as_str()) == Some("mcp")
}

fn arr(v: &Value, k: &str) -> Vec<Value> {
    v.get(k).and_then(|x| x.as_array()).cloned().unwrap_or_default()
}

/// `LISTED_UNDER` (2.6.4, #70136): the local agent CLI's integration is its own integration and provider, but
/// Anthropic's row offers its sign-in and lists its account, since that is where people look for a Claude
/// subscription.
const LISTED_UNDER: [(&str, &str); 1] = [("claude-agent", "anthropic")];

fn listed_under(id: &str) -> Option<&'static str> {
    LISTED_UNDER.iter().find(|(member, _)| *member == id).map(|(_, parent)| *parent)
}

/// `integrationOptions`: the popular integrations first, then by name and ID. OpenCode Go connects through OpenCode,
/// so it is only listed for people who already saved a Go key (2.4.1, #65466); an integration listed under another
/// one that is present has no row of its own.
pub fn integration_options(list: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = list
        .iter()
        .filter(|i| s(i, "id") != "opencode-go" || !credential_connections(i).is_empty())
        .filter(|i| listed_under(s(i, "id")).is_none_or(|parent| !list.iter().any(|x| s(x, "id") == parent)))
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        priority(s(a, "id"))
            .cmp(&priority(s(b, "id")))
            .then(locale::compare(s(a, "name"), s(b, "name")))
            .then(locale::compare(s(a, "id"), s(b, "id")))
    });
    out
}

/// The `DialogIntegration` list: the MCP dialog signs its servers in through `only` (`integrationID`);
/// the connect menu leaves MCP integrations to it.
pub fn listed_integrations(list: &[Value], only: Option<&str>) -> Vec<Value> {
    integration_options(list)
        .into_iter()
        .filter(|i| match only {
            None => !is_mcp(i),
            Some(o) => s(i, "id") == o,
        })
        .collect()
}

/// `integrationMembers`: the integration and the ones listed under it, whose sign-ins and accounts its row offers.
pub fn integration_members(integration: &Value, list: &[Value]) -> Vec<Value> {
    let id = s(integration, "id");
    let mut out = vec![integration.clone()];
    out.extend(list.iter().filter(|x| listed_under(s(x, "id")) == Some(id)).cloned());
    out
}

/// One way to connect a row: a member integration and one of its methods.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub integration: Value,
    pub method: Value,
}

/// `connectChoices`: every member's methods, API keys last.
pub fn connect_choices(members: &[Value]) -> Vec<Choice> {
    let mut out: Vec<Choice> =
        members.iter().flat_map(|i| connect_methods(i).into_iter().map(move |m| Choice { integration: i.clone(), method: m })).collect();
    out.sort_by_key(|c| s(&c.method, "type") == "key");
    out
}

/// `connectMethods`: every method but environment discovery, API keys last.
pub fn connect_methods(i: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = arr(i, "methods").into_iter().filter(|m| s(m, "type") != "env").collect();
    out.sort_by_key(|m| s(m, "type") == "key");
    out
}

/// `credentialConnections`: the saved (removable) connections.
pub fn credential_connections(i: &Value) -> Vec<Value> {
    arr(i, "connections").into_iter().filter(|c| s(c, "type") == "credential").collect()
}

/// `connectionSummary`: a count keeps several long labels from squeezing the name off the row.
pub fn connection_summary(i: &Value) -> String {
    connections_summary(&arr(i, "connections"))
}

/// [`connection_summary`] of a row's connections, its members' included.
pub fn connections_summary(connections: &[Value]) -> String {
    if connections.len() > 1 {
        return format!("{} connections", connections.len());
    }
    match connections.first() {
        None => String::new(),
        Some(c) if s(c, "type") == "credential" => s(c, "label").to_string(),
        Some(c) => format!("${}", s(c, "name")),
    }
}

/// `hasConnectedProvider`: any stored or detected connection (a credential or an environment variable), or a listed
/// provider with models beyond the keyless OpenCode catalog, such as one declared only in config (2.4.1, #65793).
pub fn has_connected_provider(
    integrations: &[Value],
    providers: &[crate::api::types::ProviderInfo],
    models: &[crate::api::types::ModelInfo],
) -> bool {
    if integrations.iter().any(|i| !arr(i, "connections").is_empty()) {
        return true;
    }
    models
        .iter()
        .any(|m| m.provider_id != "opencode" && m.status != "deprecated" && providers.iter().any(|p| p.id == m.provider_id))
}

fn status_of(c: &Value) -> Option<&Value> {
    c.get("status").filter(|x| !x.is_null())
}

/// `active(field, answer)`: a `when` condition needs its key answered.
fn active(f: &Value, answer: &Map<String, Value>) -> bool {
    if form::kind(f) == "external" {
        return true;
    }
    let Some(when) = f.get("when").and_then(|w| w.as_array()) else { return true };
    when.iter().all(|w| {
        let Some(value) = answer.get(s(w, "key")) else { return false };
        let target = w.get("value").cloned().unwrap_or(Value::Null);
        let hit = match value.as_array() {
            Some(items) => {
                let text = match &target {
                    Value::String(t) => t.clone(),
                    other => other.to_string(),
                };
                items.iter().any(|x| x.as_str() == Some(text.as_str()))
            }
            None => *value == target,
        };
        if s(w, "op") == "eq" { hit } else { !hit }
    })
}

/// JS `String(value)`.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map(locale::js_number).unwrap_or_else(|| n.to_string()),
        other => other.to_string(),
    }
}

/// JS `Number(text)` for a trimmed input: empty is 0, anything unparsable is NaN (`None`).
fn js_number(text: &str) -> Option<f64> {
    if text.is_empty() {
        return Some(0.0);
    }
    match text {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    if text.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
        return None;
    }
    text.parse::<f64>().ok()
}

/// The paste prompt's status line (`OAuthAuto` with `paste: true`).
pub const PASTE_WAITING: &str =
    "Waiting for authorization… Press enter to open the link. If the browser can't reach this machine, paste the URL it was redirected to.";

/// Where a finished connection leads.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub dir: String,
    /// `onConnected` opens the model list for the new provider.
    pub then_models: bool,
    /// `onConnected` of an MCP server's sign-in (2.2.7): back to `/mcp` with this server selected.
    pub mcp_server: Option<String>,
}

#[derive(Clone, Debug)]
enum After {
    Key,
    External,
    OAuth,
}

#[derive(Clone, Debug)]
enum FieldState {
    Plain,
    Multi(Vec<String>),
    /// The multiselect's "Type your own answer" prompt.
    MultiCustom(Vec<String>),
    External(bool),
}

#[derive(Clone, Debug)]
struct FormRun {
    title: String,
    fields: Vec<Value>,
    index: usize,
    answer: Map<String, Value>,
    integration: Value,
    method: Value,
    after: After,
    state: FieldState,
}

#[derive(Clone, Debug)]
enum Step {
    List { only: Option<String>, auto: bool },
    Manage { members: Vec<Value>, choices: Vec<Choice>, deleting: Option<String>, selected: Option<String> },
    Methods { choices: Vec<Choice> },
    Rename { members: Vec<Value>, choices: Vec<Choice>, credential: String },
    Form(Box<FormRun>),
    Key { integration: Value, answer: Option<Value> },
    Waiting,
    OAuthAuto { integration: Value, attempt: Value, settled: bool },
    OAuthCode { integration: Value, attempt: Value, settled: bool },
    CommandStarting,
    CommandPending { integration: Value, attempt: Value, settled: bool },
}

#[derive(Clone, Debug)]
struct Live {
    token: u64,
    ctx: Ctx,
    step: Step,
}

/// The live integration dialogs.
#[derive(Clone, Debug, Default)]
pub struct Flows {
    live: Vec<Live>,
    next: u64,
}

impl App {
    // ---- entry points --------------------------------------------------------

    /// `DialogIntegration`: `/connect`, the model list's "Connect an integration" (both continue to
    /// the model list), the prompt's "Connect an integration to send prompts", and an MCP server that
    /// needs a sign-in (`integrationID` with `autoConnect`).
    pub fn open_integrations(&mut self, then_models: bool, only: Option<String>, auto: bool) {
        self.open_integrations_ctx(Ctx { dir: self.location_dir(), then_models, mcp_server: None }, only, auto);
    }

    fn open_integrations_ctx(&mut self, ctx: Ctx, only: Option<String>, auto: bool) {
        let sel = self.integration_list_select(&ctx, only.as_deref());
        self.integration_show(ctx.clone(), Step::List { only: only.clone(), auto }, Dialog::select(PURPOSE, sel, Size::Medium));
        if auto {
            self.integration_auto_connect();
        }
    }

    /// `DialogMcp`: a server that needs a sign-in through an integration enters its sign-in.
    pub fn mcp_sign_in(&mut self, name: &str) -> bool {
        let server = self.loc().and_then(|l| l.mcp.clone()).unwrap_or_default().into_iter().find(|s| s.name == name);
        let Some(id) = server.filter(|s| s.status.status == "needs_auth").and_then(|s| s.integration_id) else { return false };
        // `dialog.replace`: the sign-in takes the MCP dialog's place, and comes back to it once connected.
        self.dialogs.retain(|d| d.purpose != "mcp");
        self.open_integrations_ctx(Ctx { dir: self.location_dir(), then_models: false, mcp_server: Some(name.to_string()) }, Some(id), true);
        true
    }

    fn integrations_at(&self, dir: &str) -> Vec<Value> {
        self.store.locations.get(dir).and_then(|l| l.integrations.clone()).unwrap_or_default()
    }

    fn integration_current(&self, ctx: &Ctx, fallback: &Value) -> Value {
        let id = s(fallback, "id");
        self.integrations_at(&ctx.dir).into_iter().find(|i| s(i, "id") == id).unwrap_or_else(|| fallback.clone())
    }

    // ---- flow plumbing ---------------------------------------------------------

    fn integration_show(&mut self, ctx: Ctx, step: Step, mut d: Dialog) -> u64 {
        let token = self.integration.next;
        self.integration.next += 1;
        d.purpose = PURPOSE.into();
        d.data = json!({ "flow": token });
        self.integration.live.push(Live { token, ctx, step });
        self.open_dialog(d);
        token
    }

    fn integration_shown(&self, token: u64) -> bool {
        self.dialogs.iter().any(|d| d.purpose == PURPOSE && d.data.get("flow").and_then(|f| f.as_u64()) == Some(token))
    }

    fn integration_top(&self) -> Option<u64> {
        self.dialogs.last().filter(|d| d.purpose == PURPOSE).and_then(|d| d.data.get("flow").and_then(|f| f.as_u64()))
    }

    /// The step of the top integration dialog (tests).
    #[cfg(test)]
    pub fn integration_top_step(&self) -> Option<&'static str> {
        let token = self.integration_top()?;
        self.integration.live.iter().find(|l| l.token == token).map(|l| match l.step {
            Step::List { .. } => "list",
            Step::Manage { .. } => "manage",
            Step::Methods { .. } => "methods",
            Step::Rename { .. } => "rename",
            Step::Form(_) => "form",
            Step::Key { .. } => "key",
            Step::Waiting => "waiting",
            Step::OAuthAuto { .. } => "auto",
            Step::OAuthCode { .. } => "code",
            Step::CommandStarting => "command-starting",
            Step::CommandPending { .. } => "command",
        })
    }

    fn live(&mut self, token: u64) -> Option<&mut Live> {
        self.integration.live.iter_mut().find(|l| l.token == token)
    }

    fn top_dialog(&mut self, token: u64) -> Option<&mut Dialog> {
        self.dialogs.iter_mut().rev().find(|d| d.purpose == PURPOSE && d.data.get("flow").and_then(|f| f.as_u64()) == Some(token))
    }

    /// `onCleanup` of the steps whose dialog left the stack: cancel unsettled attempts.
    pub fn integration_reconcile(&mut self) {
        if self.integration.live.is_empty() {
            return;
        }
        let shown: Vec<u64> = self.dialogs.iter().filter(|d| d.purpose == PURPOSE).filter_map(|d| d.data.get("flow").and_then(|f| f.as_u64())).collect();
        let (keep, gone): (Vec<Live>, Vec<Live>) = std::mem::take(&mut self.integration.live).into_iter().partition(|l| shown.contains(&l.token));
        self.integration.live = keep;
        for l in gone {
            let dir = l.ctx.dir.clone();
            let c = self.client.clone();
            match l.step {
                Step::OAuthAuto { integration, attempt, settled: false } | Step::OAuthCode { integration, attempt, settled: false } => {
                    let (id, attempt) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string());
                    self.spawn(async move { c.integration_oauth_cancel(&id, &attempt, Some(&dir)).await }, |_, _| {});
                }
                Step::CommandPending { integration, attempt, settled: false } => {
                    let (id, attempt) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string());
                    self.spawn(async move { c.integration_command_cancel(&id, &attempt, Some(&dir)).await }, |_, _| {});
                }
                _ => {}
            }
        }
    }

    /// The location's integrations changed: refresh an open list or account manager.
    pub fn integration_catalog_changed(&mut self, dir: &str) {
        let Some(token) = self.integration_top() else { return };
        let Some(live) = self.integration.live.iter().find(|l| l.token == token).cloned() else { return };
        if live.ctx.dir != dir {
            return;
        }
        match &live.step {
            Step::List { only, auto } => {
                if *auto && self.integration_auto_connect() {
                    return;
                }
                let fresh = self.integration_list_select(&live.ctx, only.as_deref());
                self.integration_refresh_select(token, fresh);
            }
            Step::Manage { members, choices, deleting, selected } => {
                let fresh = self.manage_select(&live.ctx, members, choices, deleting.as_deref(), selected.as_deref());
                self.integration_refresh_select(token, fresh);
            }
            _ => {}
        }
    }

    /// Swap a select's options in place, keeping the filter and the selected value (`preserveSelection`).
    fn integration_refresh_select(&mut self, token: u64, fresh: Select) {
        let Some(sel) = self.top_dialog(token).and_then(|d| d.sel()) else { return };
        let value = sel.selected_value();
        let (filter, scroll, index) = (sel.filter.clone(), sel.scroll, sel.selected);
        *sel = fresh;
        sel.filter = filter;
        sel.scroll = scroll;
        let visible = sel.visible();
        sel.selected = value
            .and_then(|v| visible.iter().position(|i| sel.options[*i].value == v))
            .unwrap_or_else(|| index.min(visible.len().saturating_sub(1)));
        self.dirty = true;
    }

    /// `autoConnect`: go straight to the only listed integration's accounts or methods.
    fn integration_auto_connect(&mut self) -> bool {
        let Some(token) = self.integration_top() else { return false };
        let Some(Live { ctx, step: Step::List { only, auto: true }, .. }) = self.integration.live.iter().find(|l| l.token == token).cloned() else { return false };
        let all = self.integrations_at(&ctx.dir);
        let list = listed_integrations(&all, only.as_deref());
        let Some(integration) = list.into_iter().next() else { return false };
        self.integration_open_row(ctx, integration, &all);
        true
    }

    // ---- the integration list ----------------------------------------------------

    fn integration_list_select(&self, ctx: &Ctx, only: Option<&str>) -> Select {
        let t = self.theme().dialog().clone();
        let all = self.integrations_at(&ctx.dir);
        let options: Vec<Opt> = listed_integrations(&all, only)
            .into_iter()
            .map(|i| {
                let members = integration_members(&i, &all);
                let choices = connect_choices(&members);
                let credentials: Vec<Value> = members.iter().flat_map(credential_connections).collect();
                let connections: Vec<Value> = members.iter().flat_map(|m| arr(m, "connections")).collect();
                let id = s(&i, "id").to_string();
                let category = if PRIORITY.contains(&id.as_str()) {
                    "Popular"
                } else {
                    "Services"
                };
                // The integration's own status covers a sign-in nobody has made yet, which has no connection to carry
                // one.
                let status = members.iter().any(|m| {
                    arr(m, "connections").first().and_then(status_of).or_else(|| m.pointer("/experimental/status").filter(|x| !x.is_null())).is_some()
                });
                let mut o = Opt::new(s(&i, "name"), id.clone()).cat(category);
                // Matches the ID too, so "google" finds the Google integration that shows as "Gemini API key" (2.4.5),
                // and what is listed under the row, so the local agent CLI's name finds the row it is listed under (2.6.4).
                let mut search = vec![id];
                for m in &members[1..] {
                    search.push(s(m, "id").to_string());
                    search.push(s(m, "name").to_string());
                }
                o.search_text = Some(search.join(" "));
                if choices.is_empty() {
                    o.description = Some("Environment only".into());
                }
                if status {
                    o.footer = Some("Sign in required →".into());
                    o.footer_color = Some(t.text.feedback.warning.base);
                } else {
                    o.footer = Some(connections_summary(&connections)).filter(|f| !f.is_empty());
                }
                o.disabled = choices.is_empty() && credentials.is_empty();
                if !connections.is_empty() && !status {
                    o.gutter = Some(Seg::new("✓", fg(t.text.feedback.success.base)));
                }
                o
            })
            .collect();
        let mut sel = Select::new("Connect an integration", options);
        sel.empty = Some("No integrations available".into());
        sel.no_match = Some("No integrations found".into());
        sel
    }

    fn integration_list_selected(&mut self, ctx: Ctx, id: &str) {
        let all = self.integrations_at(&ctx.dir);
        let Some(integration) = all.iter().find(|i| s(i, "id") == id).cloned() else { return };
        self.integration_open_row(ctx, integration, &all);
    }

    /// A row's accounts when any member has one, else its sign-ins.
    fn integration_open_row(&mut self, ctx: Ctx, integration: Value, all: &[Value]) {
        let members = integration_members(&integration, all);
        let choices = connect_choices(&members);
        if members.iter().any(|m| !credential_connections(m).is_empty()) {
            self.manage_connections(ctx, members, choices);
        } else {
            self.select_method(ctx, integration, choices);
        }
    }

    // ---- the account manager -------------------------------------------------------

    /// The row's members as the location lists them now.
    fn members_current(&self, ctx: &Ctx, members: &[Value]) -> Vec<Value> {
        members.iter().map(|m| self.integration_current(ctx, m)).collect()
    }

    fn manage_select(&self, ctx: &Ctx, members: &[Value], choices: &[Choice], deleting: Option<&str>, selected: Option<&str>) -> Select {
        let t = self.theme().dialog().clone();
        let current = self.members_current(ctx, members);
        let mut credentials = member_credentials(&current);
        // Each member has its own active account: an API key and the local agent CLI's login are both in use.
        let active = active_credentials(&current);
        credentials.sort_by(|(_, a), (_, b)| locale::compare(s(a, "label"), s(b, "label")).then(locale::compare(s(a, "id"), s(b, "id"))));
        let mut options = Vec::new();
        if adding(choices, &current) {
            options.push(Opt::new("Add account", "add"));
        }
        for (_, c) in &credentials {
            let id = s(c, "id");
            let confirming = deleting == Some(id);
            // A shared identity's sign-in belongs to every provider and MCP server that uses it.
            let shortcut = self.keybinds.shortcut("dialog.integration.delete");
            let title = match (confirming, identity_of(c)) {
                (true, Some(identity)) => format!("Press {shortcut} again to sign out of {identity}"),
                (true, None) => format!("Press {shortcut} again to confirm"),
                (false, _) => s(c, "label").to_string(),
            };
            let mut o = Opt::new(title, id).cat("Connected accounts");
            if status_of(c).is_some() {
                o.footer = Some("Sign in required →".into());
                o.footer_color = Some(t.text.feedback.warning.base);
            }
            o.current = active.iter().any(|a| a == id);
            if confirming {
                o.bg = Some(t.background.action.destructive.focused);
                o.fg = Some(t.text.action.destructive.focused);
            }
            options.push(o);
        }
        let mut sel = Select::new(s(&current[0], "name"), options);
        sel.focus_current = false;
        let account = selected.is_some_and(|v| v != "add");
        // An identity's sign-in keeps the name the identity gives it.
        let shared = selected.is_some_and(|v| identity_in(&current, v).is_some());
        let mut rename = Action::new("dialog.integration.rename", "rename").hidden(!account || shared);
        rename.disabled = !account || shared;
        let mut delete = Action::new("dialog.integration.delete", if self.new_designs() { "remove account" } else { "delete" }).hidden(!account);
        delete.disabled = !account;
        sel.actions = vec![rename, delete];
        sel
    }

    fn manage_connections(&mut self, ctx: Ctx, members: Vec<Value>, choices: Vec<Choice>) {
        let current = self.members_current(&ctx, &members);
        let selected = if adding(&choices, &current) {
            Some("add".to_string())
        } else {
            member_credentials(&members).first().map(|(_, c)| s(c, "id").to_string())
        };
        let sel = self.manage_select(&ctx, &members, &choices, None, selected.as_deref());
        self.integration_show(ctx, Step::Manage { members, choices, deleting: None, selected }, Dialog::select(PURPOSE, sel, Size::Medium));
    }

    fn manage_rebuild(&mut self, token: u64) {
        let Some(Live { ctx, step: Step::Manage { members, choices, deleting, selected }, .. }) = self.live(token).cloned() else { return };
        let fresh = self.manage_select(&ctx, &members, &choices, deleting.as_deref(), selected.as_deref());
        self.integration_refresh_select(token, fresh);
    }

    fn manage_chosen(&mut self, ctx: Ctx, members: Vec<Value>, choices: Vec<Choice>, value: &str) {
        let current = self.members_current(&ctx, &members);
        let integration = current[0].clone();
        if value == "add" {
            self.select_method(ctx, integration, choices);
            return;
        }
        let credentials = member_credentials(&current);
        let Some((member, c)) = credentials.iter().find(|(_, c)| s(c, "id") == value) else { return };
        if let Some(status) = status_of(c) {
            if let Some(url) = status.get("url").and_then(|u| u.as_str()) {
                if let Err(e) = open_url(url) {
                    self.toast(Toast::new("error", e));
                }
                return;
            }
            // Signs in again with the member's own methods.
            let own: Vec<Choice> = choices.into_iter().filter(|ch| s(&ch.integration, "id") == s(member, "id")).collect();
            self.select_method(ctx, integration, own);
            return;
        }
        if active_credentials(&current).iter().any(|a| a == value) {
            return;
        }
        let c = self.client.clone();
        let id = value.to_string();
        self.spawn(async move { c.credential_activate(&id).await }, |app, r| {
            if let Err(e) = r {
                app.toast_error(&e);
            }
        });
    }

    fn manage_action(&mut self, token: u64, action: &str, value: Option<String>) {
        let Some(Live { ctx, step: Step::Manage { members, choices, deleting, .. }, .. }) = self.live(token).cloned() else { return };
        let Some(value) = value.filter(|v| v != "add") else { return };
        let current = self.members_current(&ctx, &members);
        match action {
            "dialog.integration.rename" => {
                if identity_in(&current, &value).is_some() {
                    return;
                }
                let label = member_credentials(&current).iter().find(|(_, c)| s(c, "id") == value).map(|(_, c)| s(c, "label").to_string()).unwrap_or_default();
                let d = Dialog::new(PURPOSE, Body::Prompt(PromptDialog::new("Rename account", "Account name", &label)));
                self.integration_show(ctx, Step::Rename { members, choices, credential: value }, d);
            }
            "dialog.integration.delete" => {
                if deleting.as_deref() != Some(value.as_str()) {
                    if let Some(Live { step: Step::Manage { deleting, .. }, .. }) = self.live(token) {
                        *deleting = Some(value);
                    }
                    self.manage_rebuild(token);
                    return;
                }
                let last = member_credentials(&current).len() == 1;
                let name = s(&members[0], "name").to_string();
                let signed_out = identity_in(&current, &value);
                let c = self.client.clone();
                self.spawn(async move { c.credential_remove(&value).await }, move |app, r| {
                    if let Some(Live { step: Step::Manage { deleting, .. }, .. }) = app.live(token) {
                        *deleting = None;
                    }
                    app.manage_rebuild(token);
                    match r {
                        Ok(()) => {
                            if last {
                                let message = match &signed_out {
                                    Some(identity) => format!("Signed out of {identity} everywhere"),
                                    None => format!("Disconnected {name}"),
                                };
                                app.toast(Toast::new("success", message));
                                app.dialogs.clear();
                            }
                        }
                        Err(e) => app.toast_error(&e),
                    }
                    app.dirty = true;
                });
            }
            _ => {}
        }
    }

    fn rename_submit(&mut self, token: u64, text: &str) {
        let Some(Live { ctx, step: Step::Rename { members, choices, credential }, .. }) = self.live(token).cloned() else { return };
        let label = text.trim().to_string();
        if label.is_empty() {
            return;
        }
        let c = self.client.clone();
        self.spawn(async move { c.credential_update(&credential, &label).await }, move |app, r| match r {
            Ok(()) => app.manage_connections(ctx, members, choices),
            Err(e) => app.toast_error(&e),
        });
    }

    // ---- methods ---------------------------------------------------------------------

    fn select_method(&mut self, ctx: Ctx, integration: Value, choices: Vec<Choice>) {
        if choices.len() == 1 {
            let Choice { integration, method } = choices[0].clone();
            self.open_method(ctx, integration, method);
            return;
        }
        let options = choices
            .iter()
            .map(|c| {
                let m = &c.method;
                if s(m, "type") == "key" {
                    Opt::new(m.get("label").and_then(|l| l.as_str()).unwrap_or("API key"), "key")
                } else {
                    Opt::new(s(m, "label"), s(m, "id"))
                }
            })
            .collect();
        let mut sel = Select::new(format!("Connect {}", s(&integration, "name")), options);
        // The new designs leave out the search in this short list.
        sel.render_filter = !self.new_designs();
        self.integration_show(ctx, Step::Methods { choices }, Dialog::select(PURPOSE, sel, Size::Medium));
    }

    fn open_method(&mut self, ctx: Ctx, integration: Value, method: Value) {
        let title = match s(&method, "type") {
            "key" => method.get("label").and_then(|l| l.as_str()).map(|l| l.to_string()).unwrap_or_else(|| format!("Connect {}", s(&integration, "name"))),
            _ => s(&method, "label").to_string(),
        };
        let after = match s(&method, "type") {
            "key" => After::Key,
            "command" => {
                self.command_start(ctx, integration, method);
                return;
            }
            "external" => After::External,
            _ => After::OAuth,
        };
        match method.get("form").and_then(|f| f.as_array()).cloned() {
            Some(fields) => {
                let run = FormRun { title, fields, index: 0, answer: Map::new(), integration, method, after, state: FieldState::Plain };
                self.iform_advance(ctx, run);
            }
            None => self.iform_done(ctx, integration, method, after, None),
        }
    }

    fn iform_done(&mut self, ctx: Ctx, integration: Value, method: Value, after: After, answer: Option<Value>) {
        match after {
            After::Key => self.key_prompt(ctx, integration, method, answer),
            After::External => self.external_start(ctx, integration, method, answer),
            After::OAuth => self.oauth_start(ctx, integration, method, answer),
        }
    }

    // ---- forms (`formAnswer`) -------------------------------------------------------------

    fn iform_advance(&mut self, ctx: Ctx, mut run: FormRun) {
        while let Some(f) = run.fields.get(run.index).cloned() {
            if !active(&f, &run.answer) {
                run.index += 1;
                continue;
            }
            if form::kind(&f) != "external" && f.get("hidden").and_then(|h| h.as_bool()) == Some(true) {
                if let Some(d) = f.get("default") {
                    run.answer.insert(form::key(&f), d.clone());
                }
                run.index += 1;
                continue;
            }
            run.state = match form::kind(&f) {
                "external" => FieldState::External(false),
                "multiselect" => FieldState::Multi(f.get("default").and_then(|d| d.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default()),
                _ => FieldState::Plain,
            };
            self.iform_show(ctx, run);
            return;
        }
        let FormRun { integration, method, after, answer, .. } = run;
        self.iform_done(ctx, integration, method, after, Some(Value::Object(answer)));
    }

    fn iform_show(&mut self, ctx: Ctx, run: FormRun) {
        let f = run.fields[run.index].clone();
        let label = form::label(&f);
        let title = if label.is_empty() { run.title.clone() } else { label };
        let d = match (&run.state, form::kind(&f)) {
            (FieldState::External(opened), _) => {
                let mut open = Opt::new(if *opened { "Open link again" } else { "Open link" }, "open");
                open.description = Some(s(&f, "url").to_string()).filter(|u| !u.is_empty());
                let mut done = Opt::new("I finished", "done");
                done.description = f.get("description").and_then(|d| d.as_str()).map(|d| d.to_string());
                done.disabled = !*opened;
                Dialog::select(PURPOSE, Select::new(title, vec![open, done]), Size::Medium)
            }
            (FieldState::Multi(selected), _) => {
                let invalid = form::validate(&f, Some(&json!(selected)));
                let max = f.get("maxItems").and_then(|m| m.as_f64());
                let mut options: Vec<Opt> = form::rows(&f)
                    .into_iter()
                    .map(|(v, label, desc)| {
                        let value = v.as_str().unwrap_or("").to_string();
                        let on = selected.contains(&value);
                        let mut o = Opt::new(format!("[{}] {label}", if on { "x" } else { " " }), format!("o:{value}"));
                        o.description = desc;
                        o.disabled = !on && max.is_some_and(|m| selected.len() as f64 >= m);
                        o
                    })
                    .collect();
                if form::custom(&f) {
                    options.push(Opt::new("Type your own answer", "custom"));
                }
                let mut cont = Opt::new("Continue", "submit");
                cont.description = invalid.clone();
                cont.disabled = invalid.is_some();
                options.push(cont);
                Dialog::select(PURPOSE, Select::new(title, options), Size::Medium)
            }
            (FieldState::MultiCustom(_), _) => Dialog::new(PURPOSE, Body::Prompt(PromptDialog::new(&title, "Type your own answer", ""))),
            (FieldState::Plain, "boolean") | (FieldState::Plain, "string") if form::kind(&f) == "boolean" || form::options(&f).is_some() => {
                if form::kind(&f) == "string" && f.get("custom").and_then(|c| c.as_bool()) == Some(true) {
                    Dialog::new(PURPOSE, Body::Choice(Box::new(ChoiceField::new(f.clone()))))
                } else {
                    let rows: Vec<(Value, String, Option<String>)> = if form::kind(&f) == "boolean" {
                        if f.get("default") == Some(&Value::Bool(false)) {
                            vec![(json!(false), "No".into(), None), (json!(true), "Yes".into(), None)]
                        } else {
                            vec![(json!(true), "Yes".into(), None), (json!(false), "No".into(), None)]
                        }
                    } else {
                        form::rows(&f)
                    };
                    let mut options: Vec<Opt> = rows
                        .into_iter()
                        .map(|(v, label, desc)| {
                            let mut o = Opt::new(label, format!("j:{v}"));
                            o.description = desc;
                            o
                        })
                        .collect();
                    if f.get("required").and_then(|r| r.as_bool()) != Some(true) {
                        options.push(Opt::new("Skip", "skip"));
                    }
                    let mut sel = Select::new(title, options);
                    if form::kind(&f) == "string" {
                        sel.current = f.get("default").map(|d| format!("j:{d}"));
                    }
                    Dialog::select(PURPOSE, sel, Size::Medium)
                }
            }
            _ => {
                let placeholder = if form::kind(&f) == "string" { s(&f, "placeholder").to_string() } else { String::new() };
                let initial = f.get("default").map(js_string).unwrap_or_default();
                let mut p = PromptDialog::new(&title, &placeholder, &initial);
                // Without a description or an error there is no description box, so no row (2.4.1, #64944).
                p.description = self.text_field_description(&f, None);
                Dialog::new(PURPOSE, Body::Prompt(p))
            }
        };
        self.integration_show(ctx, Step::Form(Box::new(run)), d);
    }

    fn text_field_description(&self, f: &Value, error: Option<&str>) -> Vec<(String, crate::theme::Rgba)> {
        let t = self.theme().dialog();
        let mut out = Vec::new();
        if let Some(d) = f.get("description").and_then(|d| d.as_str()) {
            out.push((d.to_string(), t.text.muted));
        }
        if let Some(e) = error {
            if !out.is_empty() {
                out.push((String::new(), t.text.muted));
            }
            out.push((e.to_string(), t.text.feedback.error.base));
        }
        self.prewrap(out)
    }

    /// A field answered (`None`: skipped); go to the next one.
    fn iform_answer(&mut self, ctx: Ctx, mut run: FormRun, value: Option<Value>) {
        if let Some(v) = value {
            run.answer.insert(form::key(&run.fields[run.index]), v);
        }
        run.index += 1;
        run.state = FieldState::Plain;
        self.iform_advance(ctx, run);
    }

    fn iform_select(&mut self, token: u64, value: &str) {
        let Some(Live { ctx, step: Step::Form(run), .. }) = self.live(token).cloned() else { return };
        let mut run = *run;
        let f = run.fields[run.index].clone();
        match run.state.clone() {
            FieldState::External(opened) => {
                if value == "done" {
                    self.iform_answer(ctx, run, Some(Value::Bool(true)));
                    return;
                }
                // `Opening link…` while the browser starts, then the choice again.
                let ok = open_url(s(&f, "url")).is_ok();
                run.state = FieldState::External(opened || ok);
                self.iform_show(ctx, run);
            }
            FieldState::Multi(mut selected) => match value {
                "submit" => self.iform_answer(ctx, run, Some(json!(selected))),
                "custom" => {
                    run.state = FieldState::MultiCustom(selected);
                    self.iform_show(ctx, run);
                }
                other => {
                    let item = other.strip_prefix("o:").unwrap_or(other).to_string();
                    match selected.iter().position(|x| *x == item) {
                        Some(i) => {
                            selected.remove(i);
                        }
                        None => selected.push(item),
                    }
                    run.state = FieldState::Multi(selected);
                    self.iform_show(ctx, run);
                }
            },
            _ => {
                let answer = if value == "skip" { None } else { value.strip_prefix("j:").and_then(|j| serde_json::from_str(j).ok()) };
                self.iform_answer(ctx, run, answer);
            }
        }
    }

    fn iform_submit(&mut self, token: u64, text: &str) {
        let Some(Live { ctx, step: Step::Form(run), .. }) = self.live(token).cloned() else { return };
        let mut run = *run;
        let f = run.fields[run.index].clone();
        match run.state.clone() {
            FieldState::MultiCustom(mut selected) => {
                if text.is_empty() {
                    return;
                }
                if !selected.iter().any(|x| x == text) {
                    selected.push(text.to_string());
                }
                run.state = FieldState::Multi(selected);
                self.iform_show(ctx, run);
            }
            _ if matches!(self.dialogs.last().map(|d| &d.body), Some(Body::Choice(_))) => {
                let value: Option<Value> = serde_json::from_str(text).unwrap_or(None);
                self.iform_answer(ctx, run, value);
            }
            _ => {
                let input = text.trim();
                let required = f.get("required").and_then(|r| r.as_bool()) == Some(true);
                let value = if input.is_empty() && !required {
                    None
                } else if form::kind(&f) == "string" {
                    Some(Value::String(input.to_string()))
                } else {
                    Some(js_number(input).and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null))
                };
                if let Some(invalid) = form::validate(&f, value.as_ref()) {
                    let desc = self.text_field_description(&f, Some(&invalid));
                    if let Some(Body::Prompt(p)) = self.top_dialog(token).map(|d| &mut d.body) {
                        p.description = desc;
                    }
                    return;
                }
                self.iform_answer(ctx, run, value);
            }
        }
    }

    // ---- API keys ---------------------------------------------------------------------------

    fn key_prompt(&mut self, ctx: Ctx, integration: Value, method: Value, answer: Option<Value>) {
        let title = method.get("label").and_then(|l| l.as_str()).map(|l| l.to_string()).unwrap_or_else(|| format!("Connect {}", s(&integration, "name")));
        let d = Dialog::new(PURPOSE, Body::Prompt(PromptDialog::new(&title, "API key", "")));
        self.integration_show(ctx, Step::Key { integration, answer }, d);
    }

    fn key_submit(&mut self, token: u64, key: &str) {
        let Some(Live { ctx, step: Step::Key { integration, answer }, .. }) = self.live(token).cloned() else { return };
        if key.is_empty() {
            return;
        }
        let c = self.client.clone();
        let (id, key, dir) = (s(&integration, "id").to_string(), key.to_string(), ctx.dir.clone());
        self.spawn(async move { c.integration_connect_key(&id, &key, answer, Some(&dir)).await }, move |app, r| match r {
            Ok(()) => app.integration_connected(ctx, integration, Some(token)),
            Err(e) => app.prompt_error(token, &crate::api::error_message(&e)),
        });
    }

    /// The red line above a prompt's input (`setError`).
    fn prompt_error(&mut self, token: u64, message: &str) {
        let t = self.theme().dialog().clone();
        let step = self.live(token).map(|l| l.step.clone());
        let description = match step {
            Some(Step::OAuthCode { attempt, .. }) => self.code_description(&attempt, Some(message)),
            Some(Step::OAuthAuto { attempt, .. }) => self.paste_description(&attempt, Some(message)),
            _ => self.prewrap(vec![(message.to_string(), t.text.feedback.error.base)]),
        };
        if let Some(Body::Prompt(p)) = self.top_dialog(token).map(|d| &mut d.body) {
            p.description = description;
        }
        self.dirty = true;
    }

    // ---- external sources and OAuth ---------------------------------------------------------

    /// `OAuthView` in the legacy layout: the link, the instructions, the status line and the
    /// `open o  copy c` footer (empty before an attempt exists).
    fn oauth_view(&self, title: &str, attempt: Option<&Value>, message: &str) -> TextDialog {
        let t = self.theme().dialog().clone();
        let inner = dialog_inner(self.size.0, Size::Medium);
        let mut lines: Vec<SLine> = Vec::new();
        if let Some(a) = attempt {
            for row in link_rows(s(a, "url"), inner) {
                lines.push(SLine::new(vec![Seg::new(row, fg(t.markdown.link))]));
            }
            for text in [s(a, "instructions"), s(a, "notice")] {
                if !text.is_empty() {
                    lines.push(SLine::blank());
                    lines.extend(wrapped(text, inner, fg(t.text.muted)));
                }
            }
            lines.push(SLine::blank());
        }
        lines.extend(wrapped(message, inner, fg(t.text.muted)));
        let mut td = TextDialog::new(title, lines);
        if let Some(a) = attempt {
            td.footer = Some(oauth_footer(self.new_designs(), s(a, "instructions")));
        } else {
            td.empty_footer_gap = true;
        }
        td
    }

    fn external_start(&mut self, ctx: Ctx, integration: Value, method: Value, answer: Option<Value>) {
        let d = Dialog::text(PURPOSE, self.oauth_view(s(&method, "label"), None, "Connecting…"));
        self.integration_show(ctx.clone(), Step::Waiting, d);
        let c = self.client.clone();
        let (id, mid, dir) = (s(&integration, "id").to_string(), s(&method, "id").to_string(), ctx.dir.clone());
        self.spawn(async move { c.integration_connect_external(&id, &mid, answer, Some(&dir)).await }, move |app, r| match r {
            Ok(()) => app.integration_connected(ctx, integration, None),
            Err(e) => {
                app.toast(Toast::new("error", crate::api::error_message(&e)));
                app.dialogs.clear();
            }
        });
    }

    fn oauth_start(&mut self, ctx: Ctx, integration: Value, method: Value, answer: Option<Value>) {
        let title = s(&method, "label").to_string();
        let d = Dialog::text(PURPOSE, self.oauth_view(&title, None, "Starting authorization…"));
        let token = Some(self.integration_show(ctx.clone(), Step::Waiting, d));
        let c = self.client.clone();
        let (id, mid, dir) = (s(&integration, "id").to_string(), s(&method, "id").to_string(), ctx.dir.clone());
        self.spawn(async move { c.integration_oauth_connect(&id, &mid, answer, Some(&dir)).await }, move |app, r| match r {
            Ok(attempt) => {
                // Closed while starting: the attempt it started is cancelled (2.6.4, #70997).
                if token.is_some_and(|t| !app.integration_shown(t)) {
                    let c = app.client.clone();
                    let (id, aid, dir) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string(), ctx.dir.clone());
                    app.spawn(async move { c.integration_oauth_cancel(&id, &aid, Some(&dir)).await }, |_, _| {});
                    return;
                }
                if s(&attempt, "mode") == "code" {
                    app.oauth_code(ctx, integration, title, attempt);
                } else {
                    app.oauth_auto(ctx, integration, title, attempt);
                }
            }
            Err(e) => {
                if token.is_some_and(|t| !app.integration_shown(t)) {
                    return;
                }
                app.toast(Toast::new("error", crate::api::error_message(&e)));
                app.dialogs.clear();
            }
        });
    }

    fn oauth_auto(&mut self, ctx: Ctx, integration: Value, title: String, attempt: Value) {
        let d = if attempt.get("paste").and_then(|p| p.as_bool()) == Some(true) {
            // 2.2.7 (#61706): an attempt that accepts a pasted redirect URL is a prompt; the poll keeps running.
            let mut p = PromptDialog::new(&title, "Redirect URL", "");
            p.description = self.paste_description(&attempt, None);
            p.actions = vec![("copy link".into(), "dialog.integration.copy".into())];
            Dialog::new(PURPOSE, Body::Prompt(p))
        } else {
            Dialog::text(PURPOSE, self.oauth_view(&title, Some(&attempt), "Waiting for authorization…"))
        };
        // A long link and notice raise the dialog rather than lose rows off the bottom (2.6.4).
        let mut d = d;
        d.fit = true;
        let token = self.integration_show(ctx, Step::OAuthAuto { integration, attempt, settled: false }, d);
        self.oauth_poll(token, false);
    }

    /// The paste prompt's description: the instructions, the link, the waiting note and the error, a row apart.
    fn paste_description(&self, attempt: &Value, error: Option<&str>) -> Vec<(String, crate::theme::Rgba)> {
        let t = self.theme().dialog();
        let mut out = self.prewrap(vec![(s(attempt, "instructions").to_string(), t.text.muted), (String::new(), t.text.muted)]);
        out.extend(self.notice_rows(attempt));
        out.push((self.link_rows(s(attempt, "url")), t.markdown.link));
        out.extend(self.prewrap(vec![(String::new(), t.text.muted), (PASTE_WAITING.to_string(), t.text.muted)]));
        if let Some(e) = error {
            out.extend(self.prewrap(vec![(String::new(), t.text.muted), (e.to_string(), t.text.feedback.error.base)]));
        }
        out
    }

    /// Enter in the paste prompt: an empty value opens the link, anything else is sent as the redirect URL
    /// (`integration.oauth.complete`); the attempt then settles through its status.
    fn paste_submit(&mut self, token: u64, value: &str) {
        let Some(Live { ctx, step: Step::OAuthAuto { integration, attempt, .. }, .. }) = self.live(token).cloned() else { return };
        if value.trim().is_empty() {
            self.oauth_key(token, "o");
            return;
        }
        let description = self.paste_description(&attempt, None);
        if let Some(Body::Prompt(p)) = self.top_dialog(token).map(|d| &mut d.body) {
            p.description = description;
        }
        let c = self.client.clone();
        let (id, aid, dir, code) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string(), ctx.dir.clone(), value.to_string());
        self.spawn(async move { c.integration_oauth_complete(&id, &aid, &code, Some(&dir)).await }, move |app, r| {
            if let Err(e) = r {
                app.prompt_error(token, &crate::api::error_message(&e));
            }
        });
    }

    fn oauth_poll(&mut self, token: u64, wait: bool) {
        let Some(Live { ctx, step: Step::OAuthAuto { integration, attempt, .. }, .. }) = self.live(token).cloned() else { return };
        let c = self.client.clone();
        let (id, aid, dir) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string(), ctx.dir.clone());
        self.spawn(
            async move {
                if wait {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                c.integration_oauth_status(&id, &aid, Some(&dir)).await
            },
            move |app, r| {
                if !app.integration_shown(token) {
                    return;
                }
                let status = match r {
                    Ok(v) => v,
                    Err(e) => {
                        // The server may not have the attempt's integration yet: keep asking until the attempt expires
                        // (2.6.4, #70997). Any other failed check doesn't end the attempt, so closing still cancels it.
                        if retry_status(&e, &attempt, app.now()) {
                            app.oauth_poll(token, true);
                            return;
                        }
                        app.toast(Toast::new("error", crate::api::error_message(&e)));
                        app.dialogs.clear();
                        return;
                    }
                };
                match s(&status, "status") {
                    "pending" => app.oauth_poll(token, true),
                    "complete" => {
                        app.settle(token);
                        app.integration_connected(ctx, integration, None);
                    }
                    other => {
                        app.settle(token);
                        let message = if other == "failed" { s(&status, "message").to_string() } else { "Authorization expired".to_string() };
                        app.toast(Toast::new("error", message));
                        app.dialogs.clear();
                    }
                }
            },
        );
    }

    fn settle(&mut self, token: u64) {
        if let Some(l) = self.live(token) {
            match &mut l.step {
                Step::OAuthAuto { settled, .. } | Step::OAuthCode { settled, .. } | Step::CommandPending { settled, .. } => *settled = true,
                _ => {}
            }
        }
    }

    /// `o` (enter under the new designs) opens the authorization URL, `c` copies the device code (or the URL).
    fn oauth_key(&mut self, token: u64, key: &str) {
        let Some(Live { step: Step::OAuthAuto { attempt, .. }, .. }) = self.live(token).cloned() else { return };
        let url = s(&attempt, "url");
        let open = if self.new_designs() { "return" } else { "o" };
        match key {
            k if k == open => {
                if open_url(url).is_err() {
                    self.toast(Toast::new("error", "Could not open the browser. Copy the URL and continue manually."));
                }
            }
            "c" => {
                let re = regex::Regex::new(OAUTH_CODE).unwrap();
                let value = re.find(s(&attempt, "instructions")).map(|m| m.as_str().to_string()).unwrap_or_else(|| url.to_string());
                crate::clipboard::write(&value);
                self.toast(Toast::new("info", "Copied to clipboard"));
            }
            _ => {}
        }
    }

    fn code_description(&self, attempt: &Value, error: Option<&str>) -> Vec<(String, crate::theme::Rgba)> {
        let t = self.theme().dialog();
        let mut out = self.prewrap(vec![(s(attempt, "instructions").to_string(), t.text.muted), (String::new(), t.text.muted)]);
        out.extend(self.notice_rows(attempt));
        out.push((self.link_rows(s(attempt, "url")), t.markdown.link));
        if let Some(e) = error {
            out.extend(self.prewrap(vec![(String::new(), t.text.muted), (e.to_string(), t.text.feedback.error.base)]));
        }
        out
    }

    /// An attempt's `notice` (what the sign-in means, such as which plan it uses) and the row after it.
    fn notice_rows(&self, attempt: &Value) -> Vec<(String, crate::theme::Rgba)> {
        let t = self.theme().dialog();
        let notice = s(attempt, "notice");
        if notice.is_empty() {
            return vec![];
        }
        self.prewrap(vec![(notice.to_string(), t.text.muted), (String::new(), t.text.muted)])
    }

    /// [`link_rows`] at the dialog's width, one per line.
    fn link_rows(&self, url: &str) -> String {
        link_rows(url, dialog_inner(self.size.0, Size::Medium)).join("\n")
    }

    /// Description rows wrap the way OpenTUI does (the prompt keeps the line breaks).
    fn prewrap(&self, rows: Vec<(String, crate::theme::Rgba)>) -> Vec<(String, crate::theme::Rgba)> {
        let inner = dialog_inner(self.size.0, Size::Medium);
        rows.into_iter().map(|(text, c)| (if text.is_empty() { text } else { wrap_opentui(&text, inner).join("\n") }, c)).collect()
    }

    fn oauth_code(&mut self, ctx: Ctx, integration: Value, title: String, attempt: Value) {
        let mut p = PromptDialog::new(&title, "Authorization code", "");
        p.description = self.code_description(&attempt, None);
        let mut d = Dialog::new(PURPOSE, Body::Prompt(p));
        d.fit = true;
        self.integration_show(ctx, Step::OAuthCode { integration, attempt, settled: false }, d);
    }

    fn code_submit(&mut self, token: u64, code: &str) {
        let Some(Live { ctx, step: Step::OAuthCode { integration, attempt, .. }, .. }) = self.live(token).cloned() else { return };
        if code.is_empty() {
            return;
        }
        let c = self.client.clone();
        let (id, aid, dir, code) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string(), ctx.dir.clone(), code.to_string());
        self.spawn(async move { c.integration_oauth_complete(&id, &aid, &code, Some(&dir)).await }, move |app, r| match r {
            Ok(()) => {
                app.settle(token);
                app.integration_connected(ctx, integration, None);
            }
            Err(e) => app.prompt_error(token, &crate::api::error_message(&e)),
        });
    }

    // ---- login commands ------------------------------------------------------------------------

    /// `CommandView`: a large dialog with the command's output in a raised band and a status line.
    fn command_view(&self, title: &str, output: &str, message: &str) -> TextDialog {
        let base = self.theme().clone();
        let t = base.dialog().clone();
        let inner = dialog_inner(self.size.0, Size::Large);
        let mut td = TextDialog::new(title, wrapped(output.trim(), inner, fg(base.text.base)));
        td.close_label = "esc close".into();
        td.band = Some(base.background.raised.high);
        td.post = wrapped(message, inner, fg(t.text.muted));
        td
    }

    fn command_start(&mut self, ctx: Ctx, integration: Value, method: Value) {
        let title = s(&method, "label").to_string();
        let mut d = Dialog::text(PURPOSE, self.command_view(&title, "", "Starting command…"));
        d.size = Size::Large;
        let token = self.integration_show(ctx.clone(), Step::CommandStarting, d);
        let c = self.client.clone();
        let (id, mid, dir) = (s(&integration, "id").to_string(), s(&method, "id").to_string(), ctx.dir.clone());
        self.spawn(async move { c.integration_command_connect(&id, &mid, Some(&dir)).await }, move |app, r| {
            let open = app.integration_shown(token);
            match r {
                Ok(attempt) => {
                    if !open {
                        let c = app.client.clone();
                        let (id, aid, dir) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string(), ctx.dir.clone());
                        app.spawn(async move { c.integration_command_cancel(&id, &aid, Some(&dir)).await }, |_, _| {});
                        return;
                    }
                    let mut d = Dialog::text(PURPOSE, app.command_view(&title, "", "Waiting for command to finish…"));
                    d.size = Size::Large;
                    let next = app.integration_show(ctx, Step::CommandPending { integration, attempt, settled: false }, d);
                    if let Some(d) = app.top_dialog(next) {
                        d.data["title"] = json!(title);
                    }
                    app.command_poll(next, false);
                }
                Err(e) => {
                    if open {
                        app.toast(Toast::new("error", crate::api::error_message(&e)));
                        app.dialogs.clear();
                    }
                }
            }
        });
    }

    fn command_poll(&mut self, token: u64, wait: bool) {
        let Some(Live { ctx, step: Step::CommandPending { integration, attempt, .. }, .. }) = self.live(token).cloned() else { return };
        let c = self.client.clone();
        let (id, aid, dir) = (s(&integration, "id").to_string(), s(&attempt, "attemptID").to_string(), ctx.dir.clone());
        self.spawn(
            async move {
                if wait {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                c.integration_command_status(&id, &aid, Some(&dir)).await
            },
            move |app, r| {
                if !app.integration_shown(token) {
                    return;
                }
                let status = match r {
                    Ok(v) => v,
                    Err(e) => {
                        // The server may not have the attempt's integration yet: keep asking until the attempt expires
                        // (2.6.4, #70997). Any other failed check doesn't end the attempt, so closing still cancels it.
                        if retry_status(&e, &attempt, app.now()) {
                            app.command_poll(token, true);
                            return;
                        }
                        app.toast(Toast::new("error", crate::api::error_message(&e)));
                        app.dialogs.clear();
                        return;
                    }
                };
                match s(&status, "status") {
                    "pending" => {
                        let title = app.top_dialog(token).map(|d| s(&d.data, "title").to_string()).unwrap_or_default();
                        let view = app.command_view(&title, s(&status, "message"), "Waiting for command to finish…");
                        if let Some(td) = app.top_dialog(token).and_then(|d| d.text_body()) {
                            td.lines = view.lines;
                        }
                        app.dirty = true;
                        app.command_poll(token, true);
                    }
                    "complete" => {
                        app.settle(token);
                        app.integration_connected(ctx, integration, None);
                    }
                    other => {
                        app.settle(token);
                        let message = if other == "failed" { s(&status, "message").to_string() } else { "Authentication expired".to_string() };
                        app.toast(Toast::new("error", message));
                        app.dialogs.clear();
                    }
                }
            },
        );
    }

    // ---- connected ---------------------------------------------------------------------------

    /// `connected`: reload the location's integrations, models and providers, announce it, then
    /// continue to the provider's models (or close).
    fn integration_connected(&mut self, ctx: Ctx, integration: Value, key_prompt: Option<u64>) {
        let c = self.client.clone();
        let dir = ctx.dir.clone();
        self.spawn(
            async move {
                let (i, m, p) = tokio::join!(c.integrations(Some(&dir)), c.models(Some(&dir)), c.providers(Some(&dir)));
                Ok((i?, m?, p?))
            },
            move |app, r| {
                let (i, m, p) = match r {
                    Ok(v) => v,
                    Err(e) => {
                        if let Some(token) = key_prompt {
                            app.prompt_error(token, &crate::api::error_message(&e));
                        }
                        return;
                    }
                };
                // Says who signed in. A connection nothing named is labeled after the integration, which the message
                // already says (2.6.4, #69657).
                let who = connected_as(&integration, &i).map(|label| format!(" as {label}")).unwrap_or_default();
                let loc = app.store.location_mut(&ctx.dir);
                loc.integrations = Some(i);
                loc.models = Some(m);
                loc.providers = Some(p);
                app.toast(Toast::new("success", format!("Connected {}{who}", s(&integration, "name"))));
                if ctx.then_models {
                    // One integration can serve several providers, so the picker lists all of them (2.4.3). A gateway
                    // has no provider until it discovers its models, so the picker decides once they have had time to
                    // arrive (2.6.4, #70165).
                    let id = s(&integration, "id");
                    if !app.select_sign_in_default(id) {
                        app.open_model_dialog(Some(id.to_string()));
                    }
                } else if let Some(server) = &ctx.mcp_server {
                    app.dialogs.clear();
                    app.open_mcp_dialog_at(Some(server));
                } else {
                    app.dialogs.clear();
                }
                app.integration_catalog_changed(&ctx.dir);
                app.dirty = true;
            },
        );
    }

    /// `openAfterSignIn`: a sign-in with a recommended model (`signInDefaults`) selects it, with its variant when the
    /// model has it, and closes the dialogs. False: no recommendation, or the model isn't available.
    pub fn select_sign_in_default(&mut self, integration_id: &str) -> bool {
        let Some((model_id, variant)) = SIGN_IN_DEFAULTS.iter().find(|(id, _, _)| *id == integration_id).map(|(_, m, v)| (*m, *v)) else {
            return false;
        };
        let Some(info) = self.model_list().into_iter().find(|m| m.provider_id == integration_id && m.id == model_id) else {
            return false;
        };
        let mut model = super::ModelRef { provider_id: integration_id.into(), id: model_id.into(), variant: None };
        self.set_model(model.clone(), true);
        if info.variants.iter().any(|v| v.id == variant) {
            self.models.set_variant(&format!("{integration_id}/{model_id}"), Some(variant));
            model.variant = Some(variant.into());
            self.set_model(model, false);
        }
        self.dialogs.clear();
        true
    }

    // ---- dialog outcomes ---------------------------------------------------------------------

    /// Outcomes of an `integration` dialog. Returns false for the generic handling (closing).
    pub fn integration_outcome(&mut self, o: &Outcome) -> bool {
        let Some(token) = self.integration_top() else { return false };
        let Some(live) = self.live(token).cloned() else { return false };
        match (o, &live.step) {
            (Outcome::Select(v), Step::List { .. }) => self.integration_list_selected(live.ctx, v),
            (Outcome::Select(v), Step::Manage { members, choices, .. }) => self.manage_chosen(live.ctx, members.clone(), choices.clone(), v),
            (Outcome::Moved(v), Step::Manage { .. }) => {
                if let Some(Live { step: Step::Manage { deleting, selected, .. }, .. }) = self.live(token) {
                    *selected = Some(v.clone());
                    *deleting = None;
                }
                self.manage_rebuild(token);
            }
            (Outcome::Action(a, v), Step::Manage { .. }) => self.manage_action(token, a, v.clone()),
            (Outcome::Select(v), Step::Methods { choices }) => {
                let m = |c: &&Choice| if v == "key" { s(&c.method, "type") == "key" } else { s(&c.method, "type") != "key" && s(&c.method, "id") == v };
                if let Some(Choice { integration, method }) = choices.iter().find(m).cloned() {
                    self.open_method(live.ctx, integration, method);
                }
            }
            (Outcome::Submit(text), Step::Rename { .. }) => self.rename_submit(token, text),
            (Outcome::Select(v), Step::Form(_)) => self.iform_select(token, v),
            (Outcome::Submit(text), Step::Form(_)) => self.iform_submit(token, text),
            (Outcome::Submit(text), Step::Key { .. }) => self.key_submit(token, text),
            (Outcome::Submit(text), Step::OAuthCode { .. }) => self.code_submit(token, text),
            (Outcome::Key(k), Step::OAuthAuto { .. }) => self.oauth_key(token, k),
            (Outcome::Submit(text), Step::OAuthAuto { .. }) => self.paste_submit(token, text),
            (Outcome::Action(a, _), Step::OAuthAuto { .. }) if a == "dialog.integration.copy" => self.oauth_key(token, "c"),
            (Outcome::Close | Outcome::Back, Step::Form(_)) if matches!(self.dialogs.last().map(|d| &d.body), Some(Body::Choice(c)) if c.editing) => {
                // The header's `esc` while typing goes back to the answers.
                if let Some(Body::Choice(c)) = self.dialogs.last_mut().map(|d| &mut d.body) {
                    c.editing = false;
                    c.error = None;
                }
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    // ---- the sidebar's getting-started card ----------------------------------------------------

    /// `SidebarOnboarding`: shown while nothing is connected (and not dismissed) on tall terminals.
    pub fn onboarding_visible(&self) -> bool {
        if self.size.1 < 22 {
            return false;
        }
        // Every list has loaded (`integration`, `provider`, `model`).
        let Some(loc) = self.loc() else { return false };
        let (Some(list), Some(providers), Some(models)) = (&loc.integrations, &loc.providers, &loc.models) else { return false };
        let dismissed = self.keyed.get(ONBOARDING).and_then(|v| v.get("dismissed").and_then(|d| d.as_bool())) == Some(true);
        !dismissed && !has_connected_provider(list, providers, models)
    }

    /// The card's rows for a sidebar content width of `w`: a raised band (padding 1/2) with the
    /// `⬖` mark, the bold title and its `✕`, two muted notes and "Connect provider  /connect".
    pub fn onboarding_lines(&self, w: usize) -> Vec<SLine> {
        use crate::ui::text::bold;
        let t = self.theme();
        let bg = t.background.raised.high.tui();
        let inner = w.saturating_sub(4);
        let text_w = inner.saturating_sub(2).max(1);
        let pad = |n: usize| Seg::new(" ".repeat(n), ratatui::style::Style::default());
        let row = |segs: Vec<Seg>, first: bool| {
            let mut v = vec![pad(2), if first { seg("⬖", fg(t.text.base)) } else { pad(1) }, pad(1)];
            v.extend(segs);
            SLine::new(v).with_bg(Some(bg))
        };
        let mut out = vec![SLine::blank().with_bg(Some(bg))];
        let title = "Getting started";
        let gap = text_w.saturating_sub(title.len() + 1);
        out.push(row(vec![Seg::new(title, bold(fg(t.text.base))), pad(gap), seg("✕", fg(t.text.muted))], true).on_click(Some(crate::ui::text::Click::Custom("onboarding:dismiss".into()))));
        out.push(row(vec![], false));
        for note in ["OpenCode includes free models so you can start immediately.", "Connect from 75+ providers to use other models, including Claude, GPT, Gemini etc"] {
            for l in wrap(&[seg(note, fg(t.text.muted))], text_w, Wrap::Word) {
                out.push(row(l, false));
            }
            out.push(row(vec![], false));
        }
        let label = "Connect provider";
        let gap = text_w.saturating_sub(label.len() + "/connect".len());
        out.push(row(vec![seg(label, fg(t.text.base)), pad(gap), seg("/connect", fg(t.text.muted))], false).on_click(Some(crate::ui::text::Click::Custom("onboarding:connect".into()))));
        out.push(SLine::blank().with_bg(Some(bg)));
        out
    }

    pub fn onboarding_click(&mut self, what: &str) {
        match what {
            "dismiss" => {
                self.keyed.update(ONBOARDING, |v| {
                    if !v.is_object() {
                        *v = json!({});
                    }
                    v["dismissed"] = json!(true);
                });
            }
            _ => {
                self.run_command("provider.connect", None);
            }
        }
        self.dirty = true;
    }
}

/// Characters OpenTUI's word wrap may break after (besides spaces).
const BREAK_AFTER: &str = ".,;:!?-/\\()[]{}";

/// OpenTUI's word wrap at `w` cells: lines break at spaces (which hang) and after [`BREAK_AFTER`]; a
/// word that does not fit moves to the next line and is broken by characters when it is still too long.
pub fn wrap_opentui(text: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        // Words end after a break character or before spaces; runs of spaces are their own tokens.
        let mut tokens: Vec<(bool, String)> = Vec::new();
        for g in locale::graphemes(paragraph) {
            let space = g == " ";
            let open = match tokens.last() {
                Some((s, t)) => *s == space && (space || !t.ends_with(|c: char| BREAK_AFTER.contains(c))),
                None => false,
            };
            if open {
                tokens.last_mut().unwrap().1.push_str(g);
            } else {
                tokens.push((space, g.to_string()));
            }
        }
        let mut line = String::new();
        for (space, tok) in tokens {
            let tw = locale::width(&tok);
            let used = locale::width(&line);
            if space {
                if used + tw <= w {
                    line.push_str(&tok);
                } else {
                    out.push(std::mem::take(&mut line).trim_end().to_string());
                }
                continue;
            }
            if used + tw <= w {
                line.push_str(&tok);
                continue;
            }
            if !line.trim_end().is_empty() {
                out.push(line.trim_end().to_string());
            }
            line.clear();
            for g in locale::graphemes(&tok) {
                if locale::width(&line) + locale::width(g) > w && !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                }
                line.push_str(g);
            }
        }
        out.push(line.trim_end().to_string());
    }
    out
}

fn wrapped(text: &str, w: usize, style: ratatui::style::Style) -> Vec<SLine> {
    wrap_opentui(text, w).into_iter().map(|l| SLine::new(vec![Seg::new(l, style)])).collect()
}

/// `plugin.<id>.<key>` storage of the `opencode.sidebar.footer` built-in.
const ONBOARDING: &str = "plugin.opencode.sidebar.footer.getting-started";

/// The content width of a dialog of `size` on a terminal `cols` wide.
fn dialog_inner(cols: u16, size: Size) -> usize {
    (size.width().min(cols.saturating_sub(2)).max(10) as usize).saturating_sub(DIALOG_INSET * 2).max(1)
}

/// `openUrl` (`@opencode/util/open`): only http(s) links, through the platform opener.
pub fn open_url(input: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(input).ok().filter(|u| u.scheme() == "http" || u.scheme() == "https");
    let Some(url) = url else { return Err(format!("Only http and https links can be opened in the browser: {input}")) };
    if cfg!(test) {
        return Ok(());
    }
    let cmd = if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
    std::process::Command::new(cmd)
        .arg(url.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The OAuth footer: `open o  copy c` in the legacy layout; under the new designs `copy code c` (`copy link` without a
/// device code in the instructions) and `open link enter`.
pub(super) fn oauth_footer(nd: bool, instructions: &str) -> Footer {
    if !nd {
        return Footer { secondary: vec![FooterItem::new("open", "o"), FooterItem::new("copy", "c")], ..Default::default() };
    }
    let code = regex::Regex::new(OAUTH_CODE).unwrap().is_match(instructions);
    Footer { primary: vec![FooterItem::new(if code { "copy code" } else { "copy link" }, "c"), FooterItem::new("open link", "enter")], ..Default::default() }
}

/// The identity a connection's sign-in belongs to (`experimental.identity`, 2.5.1).
fn identity_of(connection: &Value) -> Option<String> {
    connection.get("experimental").and_then(|e| e.get("identity")).and_then(|i| i.as_str()).map(String::from)
}

/// `connected`'s "as <label>": the account a sign-in added, unless its label starts with the integration's name.
pub fn connected_as(before: &Value, after: &[Value]) -> Option<String> {
    let known: Vec<String> = credential_connections(before).iter().map(|c| s(c, "id").to_string()).collect();
    let updated = after.iter().find(|i| s(i, "id") == s(before, "id"))?;
    let added = credential_connections(updated).into_iter().find(|c| !known.iter().any(|k| k == s(c, "id")))?;
    let label = s(&added, "label");
    (!label.starts_with(s(before, "name"))).then(|| label.to_string())
}

/// `LinkRows`: a sign-in link in at most two rows, the first broken after its last `/`, `?` or `&` that fits and the
/// second cut to the width, so a long link never pushes the dialog off the screen (2.6.4, #69539).
pub fn link_rows(url: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    if url.width() <= width {
        return vec![url.to_string()];
    }
    let chars: Vec<char> = url.chars().collect();
    let head: String = chars.iter().take(width).collect();
    let cut = head.char_indices().filter(|(_, c)| matches!(c, '/' | '?' | '&')).map(|(i, _)| head[..i].chars().count()).last();
    let at = match cut {
        Some(c) if c > 0 && c < width => c + 1,
        _ => width,
    };
    let first: String = chars[..at.min(chars.len())].iter().collect();
    let rest: String = chars[at.min(chars.len())..].iter().collect();
    vec![first, locale::truncate_width(&rest, width)]
}

/// Whether a failed status check asks again: the server doesn't know the attempt's integration yet and the attempt
/// hasn't expired.
fn retry_status(e: &anyhow::Error, attempt: &Value, now: i64) -> bool {
    let not_found = e.downcast_ref::<crate::api::ApiError>().is_some_and(|a| a.tag == "IntegrationNotFoundError");
    not_found && attempt.pointer("/time/expires").and_then(|v| v.as_f64()).is_some_and(|expires| (now as f64) < expires)
}

/// The identity of the credential connection `id` of the row's members.
fn identity_in(members: &[Value], id: &str) -> Option<String> {
    member_credentials(members).iter().find(|(_, c)| s(c, "id") == id).and_then(|(_, c)| identity_of(c))
}

/// Every member's saved connections, with the member each belongs to.
fn member_credentials(members: &[Value]) -> Vec<(Value, Value)> {
    members.iter().flat_map(|m| credential_connections(m).into_iter().map(move |c| (m.clone(), c))).collect()
}

/// The active account of each member: its first saved connection.
fn active_credentials(members: &[Value]) -> Vec<String> {
    members.iter().filter_map(|m| credential_connections(m).first().map(|c| s(c, "id").to_string())).collect()
}

/// Whether the account manager offers "Add account": an identity has one sign-in, so once it is signed in another
/// account would only sign in again, and its label belongs to everything that uses the identity.
fn adding(choices: &[Choice], members: &[Value]) -> bool {
    !choices.is_empty() && !member_credentials(members).iter().any(|(_, c)| identity_of(c).is_some())
}
