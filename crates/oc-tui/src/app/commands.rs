//! Command registry (palette + slash, spec §5.10) and command execution.

use super::{App, Route, Toast};
use crate::api::types::*;
use crate::state::cycle_variant;
use crate::ui::dialog::{Action, Body, DIALOG_INSET, Dialog, Footer, FooterItem, Opt, Outcome, PromptDialog, Select, Size, TextDialog};

/// How long the model picker says a sign-in's models are loading before it says the list is empty.
pub const DISCOVERY_WAIT_MS: u64 = 10_000;
use crate::util::locale::{self, titlecase};
use serde_json::{Value, json};

#[derive(Clone, Debug, Default)]
pub struct Cmd {
    pub id: String,
    pub title: String,
    pub group: &'static str,
    pub slash: Option<&'static str>,
    pub aliases: Vec<&'static str>,
    pub args: bool,
    pub palette: bool,
    pub suggested: bool,
    pub description: Option<String>,
}

fn cmd(id: &str, title: impl Into<String>, group: &'static str) -> Cmd {
    Cmd { id: id.into(), title: title.into(), group, palette: true, ..Default::default() }
}

impl Cmd {
    fn slash(mut self, s: &'static str) -> Cmd {
        self.slash = Some(s);
        self
    }
    fn aliases(mut self, a: &[&'static str]) -> Cmd {
        self.aliases = a.to_vec();
        self
    }
    fn args(mut self) -> Cmd {
        self.args = true;
        self
    }
    fn hidden(mut self) -> Cmd {
        self.palette = false;
        self
    }
    fn suggested(mut self, s: bool) -> Cmd {
        self.suggested = s;
        self
    }
}

/// Settings rows (`dialog-config.tsx`): (category, title, path, values, labels, default).
pub fn settings() -> Vec<(&'static str, &'static str, &'static str, Vec<Value>, Vec<&'static str>, Value)> {
    let onoff = || (vec![json!(false), json!(true)], vec!["off", "on"]);
    let mut v = Vec::new();
    v.push(("Appearance", "Theme", "theme.name", vec![], vec![], json!("opencode")));
    v.push(("Appearance", "Color mode", "theme.mode", vec![json!("system"), json!("dark"), json!("light")], vec![], json!("system")));
    let (a, b) = onoff();
    v.push(("Appearance", "Animations", "animations", a, b, json!(false)));
    v.push(("Session", "Sidebar", "session.sidebar", vec![json!("hide"), json!("auto")], vec![], json!("auto")));
    let (a, b) = onoff();
    v.push(("Session", "Scrollbar", "session.scrollbar", a, b, json!(false)));
    // 2.2.7: whether sending a prompt jumps to the latest message.
    v.push(("Session", "Scroll on send", "session.submit_scroll", vec![json!("bottom"), json!("keep")], vec!["jump to latest", "keep position"], json!("bottom")));
    v.push(("Session", "Thinking", "session.thinking", vec![json!("hide"), json!("show")], vec![], json!("hide")));
    v.push(("Session", "Markdown", "session.markdown", vec![json!("source"), json!("rendered")], vec![], json!("rendered")));
    v.push(("Session", "Tool grouping", "session.grouping", vec![json!("none"), json!("auto")], vec![], json!("auto")));
    v.push(("Session", "Verbosity", "session.verbosity", vec![json!("low"), json!("medium"), json!("high")], vec![], json!("low")));
    let (a, b) = onoff();
    v.push(("Session", "Transcript images", "session.image_preview", a, b, json!(false)));
    let (a, b) = onoff();
    v.push(("Session", "TPS", "session.tps", a, b, json!(true)));
    v.push(("Session", "New session location", "session.new_location", vec![json!("launch"), json!("inherit")], vec!["launch directory", "active session"], json!("launch")));
    v.push(("Session", "Permissions", "session.permissions", vec![json!("prompt"), json!("autoaccept")], vec!["prompt", "auto accept"], json!("prompt")));
    v.push(("Tabs", "Mode", "tabs.mode", vec![json!("off"), json!("on"), json!("auto")], vec![], json!("auto")));
    v.push(("Tabs", "Scope", "tabs.scope", vec![json!("cwd"), json!("global")], vec!["current directory", "global"], json!("cwd")));
    v.push(("Tabs", "Layout", "tabs.layout", vec![json!("horizontal"), json!("vertical")], vec![], json!("horizontal")));
    v.push(("Tabs", "Indicators", "tabs.indicators", vec![json!("status"), json!("numbers")], vec!["status icons", "always show numbers"], json!("status")));
    v.push(("Diffs", "Layout", "diffs.view", vec![json!("auto"), json!("split"), json!("unified")], vec![], json!("auto")));
    v.push(("Diffs", "Wrapping", "diffs.wrap", vec![json!("none"), json!("word")], vec![], json!("word")));
    let (a, b) = onoff();
    v.push(("Diffs", "File tree", "diffs.tree", a, b, json!(true)));
    let (a, b) = onoff();
    v.push(("Diffs", "Single patch", "diffs.single", a, b, json!(false)));
    v.push(("Input", "Scroll speed", "scroll.speed", vec![], vec![], json!(3)));
    let (a, b) = onoff();
    v.push(("Input", "Acceleration", "scroll.acceleration", a, b, json!(false)));
    let (a, b) = onoff();
    v.push(("Input", "Mouse", "mouse", a, b, json!(true)));
    let (a, b) = onoff();
    v.push(("Input", "Editor context", "prompt.editor", a, b, json!(true)));
    v.push(("Input", "Large pastes", "prompt.paste", vec![json!("compact"), json!("full")], vec![], json!("compact")));
    let (a, b) = onoff();
    v.push(("Input", "Image previews", "prompt.image_preview", a, b, json!(false)));
    let (a, b) = onoff();
    v.push(("Input", "Shortcut hints", "prompt.hints", a, b, json!(true)));
    v.push(("Input", "Leader timeout", "leader.timeout", vec![], vec![], json!(2000)));
    let (a, b) = onoff();
    v.push(("Alerts", "Notifications", "attention.notifications", a, b, json!(false)));
    let (a, b) = onoff();
    v.push(("Alerts", "Sounds", "attention.sound", a, b, json!(false)));
    v.push(("Alerts", "Volume", "attention.volume", vec![], vec![], json!(0.4)));
    let (a, b) = onoff();
    v.push(("Alerts", "Release highlights", "highlights", a, b, json!(true)));
    let (a, b) = onoff();
    v.push(("Terminal", "Window title", "terminal.title", a, b, json!(true)));
    v.push(("Terminal", "Copy behavior", "terminal.copy", crate::config::COPY_MODES.iter().map(|m| json!(m)).collect(), vec![], json!(crate::config::default_copy_mode())));
    let (a, b) = onoff();
    v.push(("Debug", "Developer tools", "debug.devtools", a, b, json!(false)));
    v
}

/// A setting's description (`dialog-config.tsx`), shown below the list while it is selected under the new designs.
pub fn setting_description(path: &str) -> &'static str {
    match path {
        "theme.name" => "Color theme used across the interface",
        "theme.mode" => "Dark or light variant, or follow the system",
        "animations" => "Whether spinners and transitions animate",
        "session.sidebar" => "Whether the sidebar shows when there is room",
        "session.scrollbar" => "Whether a scrollbar is shown next to the chat",
        "session.submit_scroll" => "Whether sending a prompt jumps to the latest message",
        "session.thinking" => "Whether model thinking is shown in the chat",
        "session.markdown" => "Whether chat markdown is rendered or shown as source",
        "session.grouping" => "Whether consecutive reads and searches are grouped",
        "session.verbosity" => "How much tool activity is shown in the chat",
        "session.image_preview" => "Whether images are shown in the chat",
        "session.tps" => "Whether tokens per second are shown for responses",
        "session.new_location" => "Directory new sessions start in",
        "session.permissions" => "Whether permission requests ask you or auto accept",
        "tabs.mode" => "Whether sessions open in tabs",
        "tabs.scope" => "Whether tabs are per directory or shared everywhere",
        "tabs.layout" => "Whether tabs run along the top or down the side",
        "tabs.indicators" => "Whether tabs show status icons or always numbers",
        "diffs.view" => "Whether diffs are side by side or in one column",
        "diffs.wrap" => "Whether long lines in diffs wrap",
        "diffs.tree" => "Whether a file tree is shown next to diffs",
        "diffs.single" => "Whether diffs show one file at a time",
        "scroll.speed" => "How far each scroll step moves",
        "scroll.acceleration" => "Whether scrolling speeds up the faster you scroll",
        "mouse" => "Whether the interface responds to the mouse",
        "prompt.editor" => "Whether your editor's selection is added to prompts",
        "prompt.paste" => "Whether large pastes are summarized or shown in full",
        "prompt.image_preview" => "Whether attached images are previewed in the prompt",
        "prompt.hints" => "Whether agent and command shortcuts are shown under the prompt",
        "leader.timeout" => "How long the leader key waits for the next key",
        "attention.notifications" => "Whether to notify when a session needs attention",
        "attention.sound" => "Whether a sound plays when a session needs attention",
        "attention.volume" => "Volume of alert sounds",
        "highlights" => "Whether release highlights are shown after an update",
        "terminal.title" => "Whether the window title shows the current session",
        "terminal.copy" => "Whether selecting text copies it",
        "debug.devtools" => "Whether the developer tools bar is shown",
        _ => "",
    }
}

/// `ModelDetail` without the price: input modalities, context window and reasoning support, muted, the separators in
/// `hue.neutral.400`.
pub fn model_facts(m: &ModelInfo, t: &crate::theme::Theme) -> crate::ui::text::SLine {
    use crate::ui::text::{SLine, fg, seg};
    let modality = |v: &str| {
        if v == "pdf" {
            return "PDF".to_string();
        }
        let mut c = v.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    };
    let context = m.limit.context;
    let tokens = if context >= 1_000_000.0 {
        format!("{}M", ((context / 1_000_000.0) * 10.0).round() / 10.0)
    } else if context >= 1_000.0 {
        format!("{}K", (context / 1_000.0).round())
    } else {
        format!("{context}")
    };
    let mut facts = vec![m.capabilities.input.iter().map(|v| modality(v)).collect::<Vec<_>>().join(", "), tokens];
    if !m.variants.is_empty() {
        facts.push("Reasoning".into());
    }
    let mut segs = Vec::new();
    for (i, f) in facts.into_iter().filter(|f| !f.is_empty()).enumerate() {
        if i > 0 {
            segs.push(seg(" · ", fg(t.hue("neutral", 400))));
        }
        segs.push(seg(f, fg(t.text.muted)));
    }
    SLine::new(segs)
}

/// A setting's search keywords (`keywords`), matched by the Settings list and the palette.
pub fn setting_keywords(path: &str) -> &'static str {
    match path {
        "theme.name" => "color scheme colors",
        "theme.mode" => "dark mode light mode system theme",
        "animations" => "motion effects",
        "session.sidebar" => "side panel",
        "session.scrollbar" => "scroll bar",
        "session.submit_scroll" => "submit scroll position jump to latest follow",
        "session.thinking" => "reasoning chain of thought",
        "session.markdown" => "syntax concealment rendering",
        "session.grouping" => "transcript messages reads searches",
        "session.verbosity" => "detail activity summary transcript",
        "session.image_preview" => "attachments images tool output",
        "session.tps" => "tokens per second throughput",
        "session.new_location" => "directory cwd inherit",
        "session.permissions" => "approve accept permission requests",
        "tabs.mode" => "",
        "tabs.scope" => "",
        "tabs.layout" => "sidebar orientation left",
        "tabs.indicators" => "tab numbers number mode status icons",
        "diffs.view" => "diff layout split diff unified diff",
        "diffs.wrap" => "diff wrap word wrap line wrap",
        "diffs.tree" => "diff files",
        "diffs.single" => "one file selected file",
        "scroll.speed" => "scrolling",
        "scroll.acceleration" => "scroll acceleration",
        "mouse" => "mouse capture",
        "prompt.editor" => "file context prompt context editor selection",
        "prompt.paste" => "paste summary clipboard pasted content",
        "prompt.image_preview" => "attachments clipboard images prompt",
        "prompt.hints" => "footer hints keybind hints tab agents ctrl+p commands prompt",
        "leader.timeout" => "leader key shortcut timeout",
        "attention.notifications" => "system notifications desktop notifications alerts",
        "attention.sound" => "audio sound effects alerts",
        "attention.volume" => "sound volume audio volume",
        "highlights" => "what's new changelog release notes",
        "terminal.title" => "terminal title tab title",
        "terminal.copy" => "selection clipboard primary selection middle click",
        "debug.devtools" => "debug bar developer tools",
        _ => "",
    }
}

impl App {
    /// Reachable commands in palette order (session route, prompt, frame, app).
    pub fn commands(&self) -> Vec<Cmd> {
        let mut v: Vec<Cmd> = Vec::new();
        let in_session = self.session_id().is_some();
        let session = self.session();
        let has_revert = session.is_some_and(|s| s.revert.is_some());
        let tabs = self.config.tabs_enabled();
        // Registration order of the keymap layers: app, session route, prompt, session frame,
        // feature plugins. The palette groups by first appearance, keeping this order within groups.
        // App commands.
        v.push(cmd("command.palette.show", "Show command palette", "System").hidden());
        v.push(cmd("session.list", "Switch session", "Session").slash("sessions").aliases(&["resume", "continue"]).suggested(!self.store.sessions.is_empty()));
        v.push(cmd("session.new", "New session", "Session").slash("new").suggested(in_session));
        v.push(cmd("session.clear", "Clear session", "Session").slash("clear"));
        v.push(cmd("open.menu", "Open session or project", "Session").slash("open").aliases(&["projects", "project"]));
        if tabs {
            v.push(cmd("session.tab.close", "Close tab", "Session"));
            v.push(cmd("session.tab.reopen", "Reopen closed tab", "Session"));
            v.push(cmd("session.tab.next", "Next tab", "Session").hidden());
            v.push(cmd("session.tab.previous", "Previous tab", "Session").hidden());
            for i in 1..=10 {
                v.push(cmd(&format!("session.tab.select.{i}"), format!("Switch to tab {i}"), "Session").hidden());
            }
        } else {
            for i in 1..=9 {
                v.push(cmd(&format!("session.quick_switch.{i}"), format!("Switch to session in quick slot {i}"), "Session").hidden());
            }
        }
        v.push(cmd("model.list", "Switch model", "Agent").slash("models").suggested(true));
        v.push(cmd("model.cycle_recent", "Model cycle", "Agent").hidden());
        v.push(cmd("model.cycle_recent_reverse", "Model cycle reverse", "Agent").hidden());
        v.push(cmd("model.cycle_favorite", "Favorite cycle", "Agent").hidden());
        v.push(cmd("model.cycle_favorite_reverse", "Favorite cycle reverse", "Agent").hidden());
        v.push(cmd("agent.list", "Switch agent", "Agent").slash("agents"));
        v.push(cmd("usage.show", "View usage", "Agent").slash("usage"));
        v.push(cmd("mcp.list", "MCP servers", "Agent").slash("mcps"));
        v.push(cmd("agent.cycle", "Agent cycle", "Agent").hidden());
        v.push(cmd("variant.cycle", "Variant cycle", "Agent"));
        let has_variants = self.current_model_info().is_some_and(|m| !m.variants.is_empty());
        let mut variant = cmd("variant.list", "Switch model variant", "Agent").slash("variants").aliases(&["thinking", "effort"]);
        variant.palette = has_variants;
        v.push(variant);
        v.push(cmd("agent.cycle.reverse", "Agent cycle reverse", "Agent").hidden());
        let connected = self.has_connected_provider();
        v.push(cmd("provider.connect", "Connect an integration", "Integration").slash("connect").aliases(&["login", "auth"]).suggested(!connected));
        v.push(cmd("opencode.settings", "Open settings", "System").slash("settings").suggested(true));
        v.push(cmd("opencode.status", "View status", "System").slash("status"));
        if self.opts.updater.is_some() {
            v.push(cmd("opencode.update", "Update ocd", "System").slash("update"));
        }
        v.push(cmd("server.pair", "Pair device", "System").slash("pair").aliases(&["web"]));
        if self.opts.service.is_some() {
            v.push(cmd("service.restart", "Restart service", "System").slash("restart"));
        }
        v.push(cmd("location.reload", "Reload configuration", "System").slash("reload"));
        v.push(cmd("opencode.debug", "View debug info", "System").slash("debug"));
        v.push(cmd("theme.switch", "Switch theme", "System").slash("themes"));
        let mode = self.themes.effective_mode();
        v.push(cmd("theme.switch_mode", if mode == crate::theme::Mode::Dark { "Switch to light mode" } else { "Switch to dark mode" }, "System").hidden());
        v.push(cmd("theme.mode.lock", if self.themes.lock.is_some() { "Unlock theme mode" } else { "Lock theme mode" }, "System").hidden());
        v.push(cmd("help.show", "Help", "System").slash("help"));
        v.push(cmd("docs.open", "Open docs", "System"));
        v.push(cmd("app.exit", "Exit the app", "System").slash("exit").aliases(&["quit", "q"]));
        v.push(cmd("app.console", "Toggle console", "System"));
        if !cfg!(windows) {
            v.push(cmd("terminal.suspend", "Suspend terminal", "System").hidden());
        }
        v.push(cmd("terminal.title.toggle", if self.config.terminal_title() { "Disable terminal title" } else { "Enable terminal title" }, "System").hidden());
        v.push(cmd("app.toggle.animations", if self.config.animations() { "Disable animations" } else { "Enable animations" }, "System").hidden());
        v.push(cmd("app.toggle.file_context", if self.config.prompt_editor() { "Disable file context" } else { "Enable file context" }, "System").hidden());
        v.push(cmd("app.toggle.diffwrap", if self.config.diffs_wrap() != "none" { "Disable diff wrapping" } else { "Enable diff wrapping" }, "System").hidden());
        v.push(cmd("app.toggle.paste_summary", if self.config.prompt_paste() != "full" { "Disable paste summary" } else { "Enable paste summary" }, "System").hidden());
        if in_session {
            v.push(cmd("session.rename", "Rename session", "Session").slash("rename").args());
            v.push(cmd("session.timeline", "Jump to message", "Session").slash("timeline"));
            if self.find_available() {
                v.push(cmd("session.find", "Find in session", "Session").slash("find"));
            }
            v.push(cmd("session.fork", "Fork session", "Session").slash("fork"));
            v.push(cmd("session.compact", "Compact session", "Session").slash("compact"));
            v.push(cmd("session.undo", "Undo previous message", "Session").slash("undo"));
            if has_revert {
                v.push(cmd("session.redo", "Redo", "Session").slash("redo"));
            }
            let thinking = if self.config.thinking() == "show" { "Collapse thinking" } else { "Expand thinking" };
            v.push(cmd("session.toggle.thinking", thinking, "Session").hidden());
            v.push(cmd("session.toggle.scrollbar", "Toggle session scrollbar", "Session").hidden());
            let grouping = if self.config.grouping() == "none" { "Group related tool calls" } else { "Show tool calls individually" };
            v.push(cmd("session.toggle.exploration_grouping", grouping, "Session").hidden());
            v.push(cmd("session.verbosity.cycle", format!("Verbosity: {}", titlecase(self.config.verbosity())), "Session"));
            // `compaction_fold`: only while a compaction with a summary to fold is on screen.
            if self.shown_compaction().is_some() {
                v.push(cmd("session.compaction.toggle", "Toggle compaction summary", "Session"));
            }
            v.push(cmd("session.messages_last_user", "Jump to last user message", "Session").hidden());
            v.push(cmd("session.message.next", "Next message", "Session").hidden());
            v.push(cmd("session.message.previous", "Previous message", "Session").hidden());
            v.push(cmd("session.message.user.next", "Next user message", "Session").hidden());
            v.push(cmd("session.message.user.previous", "Previous user message", "Session").hidden());
            v.push(cmd("messages.copy", "Copy last assistant message", "Session").slash("copy"));
            v.push(cmd("session.copy.id", "Copy session ID", "Session"));
            v.push(cmd("session.copy", "Copy session transcript", "Session"));
            v.push(cmd("session.export", "Export session transcript", "Session").slash("export"));
            v.push(cmd("session.background", "Background blocking tools", "Session").hidden());
            v.push(cmd("session.child.first", "Toggle subagent picker", "Session"));
            if self.queued_prompts().len() > 0 {
                v.push(cmd("session.queued_prompts", "View queued prompts", "Prompt"));
            }
            if session.is_some_and(|s| s.parent_id.is_some()) {
                v.push(cmd("session.parent", "Go to parent session", "Session").hidden());
            }
            v.push(cmd("session.page.up", "Page up", "Session").hidden());
            v.push(cmd("session.page.down", "Page down", "Session").hidden());
            v.push(cmd("session.line.up", "Line up", "Session").hidden());
            v.push(cmd("session.line.down", "Line down", "Session").hidden());
            v.push(cmd("session.half.page.up", "Half page up", "Session").hidden());
            v.push(cmd("session.half.page.down", "Half page down", "Session").hidden());
            v.push(cmd("session.first", "First message", "Session").hidden());
            v.push(cmd("session.last", "Last message", "Session").hidden());
        }
        // Prompt commands.
        v.push(cmd("prompt.clear", "Clear prompt", "Prompt").hidden());
        v.push(cmd("prompt.submit", "Submit prompt", "Prompt").hidden());
        v.push(cmd("prompt.queue", "Queue prompt", "Prompt"));
        v.push(cmd("prompt.paste", "Paste", "Prompt").hidden());
        if self.running() {
            v.push(cmd("session.interrupt", "Interrupt session", "Session").hidden());
        }
        v.push(cmd("prompt.editor", "Open editor", "Session").slash("editor"));
        v.push(cmd("prompt.skills", "Skills", "Prompt").slash("skills"));
        v.push(cmd("session.move", "Manage workspaces", "Session").slash("worktrees"));
        if !self.editor.is_empty() {
            v.push(cmd("prompt.stash", "Stash prompt", "Prompt"));
        }
        if !self.stash.entries.is_empty() {
            v.push(cmd("prompt.stash.pop", "Stash pop", "Prompt"));
            v.push(cmd("prompt.stash.list", "Stash list", "Prompt"));
        }
        v.push(Cmd { id: "session.cd".into(), title: "Change working directory".into(), group: "", slash: Some("cd"), args: true, palette: false, ..Default::default() });
        // Session frame.
        if in_session {
            let open = self.sidebar_visible();
            v.push(cmd("session.sidebar.toggle", if open { "Hide sidebar" } else { "Show sidebar" }, "Session"));
            let right = self.terminal_visible().is_some() && self.active_panel().is_none();
            if right || self.active_panel().is_some() {
                v.push(Cmd { id: "pane.focus.left".into(), title: "Focus session pane".into(), ..Default::default() });
                v.push(Cmd { id: "pane.focus.right".into(), title: "Focus right pane".into(), ..Default::default() });
            }
            if self.terminals_available {
                v.push(cmd("terminal.toggle", if right { "Hide terminal pane" } else { "Show terminal pane" }, "Session"));
                v.push(cmd("terminal.select", "Select terminal", "Session"));
                if right {
                    v.push(cmd("terminal.close", "Close terminal pane", "Session"));
                }
                v.push(cmd("session.terminal", "New terminal", "Session").slash("terminal"));
            }
        }
        // Plugins (built-in).
        if self.builtin_active("opencode.btw") {
            v.push(Cmd { description: Some("One-shot answer from the session's context without adding to the conversation".into()), ..cmd("session.aside", "Ask a side question", "Session").slash("btw").args() });
        }
        v.push(cmd("plugins.list", "Plugins", "System").slash("plugins"));
        if self.builtin_active("opencode.diffs") {
            v.push(cmd("diff.open", "Open diff viewer", "VCS").slash("diff"));
        }
        if self.builtin_active("opencode.stats") {
            v.push(cmd("stats.open", "Usage statistics", "System").slash("stats"));
        }
        v
    }

    pub fn current_model_info(&self) -> Option<ModelInfo> {
        let m = self.current_model()?;
        self.model_list().into_iter().find(|x| x.provider_id == m.provider_id && x.id == m.id)
    }

    pub fn queued_prompts(&self) -> Vec<InboxItem> {
        self.session_id()
            .and_then(|s| self.store.pending.get(s))
            .map(|p| p.iter().filter(|i| i.kind == "user" && i.delivery == "queue").cloned().collect())
            .unwrap_or_default()
    }

    pub fn sidebar_visible(&self) -> bool {
        let Some(s) = self.session() else { return false };
        if s.parent_id.is_some() {
            return false;
        }
        if let Some(open) = self.views.get(&s.id).and_then(|v| v.sidebar_open) {
            return open;
        }
        let rail = if self.vertical_tabs() { self.rail_width() } else { 0 };
        self.config.session_sidebar() == "auto" && self.size.0.saturating_sub(rail) > 120
    }

    pub fn open_dialog(&mut self, d: Dialog) {
        self.dialogs.clear();
        self.dialogs.push(d);
        self.autocomplete = None;
        self.dirty = true;
    }

    pub fn copy(&mut self, text: &str, toast: &str) {
        crate::clipboard::write(text);
        self.info(toast);
    }

    /// Run a command by id. Returns false when it did not handle the request.
    pub fn run_command(&mut self, id: &str, args: Option<String>) -> bool {
        let sid = self.session_id().map(|s| s.to_string());
        match id {
            "command.palette.show" => self.open_palette(),
            "session.list" => self.open_session_list(),
            "session.new" | "session.clear" => {
                if id == "session.clear"
                    && let Some(s) = &sid
                {
                    let root = self.store.root(s);
                    self.close_tab(&root);
                }
                self.dialogs.clear();
                self.navigate(Route::Home);
            }
            "open.menu" => self.open_open_dialog(),
            "model.list" => self.open_model_dialog(None),
            "agent.list" => {
                let current = self.current_agent().map(|a| a.id);
                let opts: Vec<Opt> = self.agents().into_iter().map(|a| Opt::new(a.id.clone(), a.id.clone()).desc(a.description.unwrap_or_default())).collect();
                let mut s = Select::new("Select agent", opts);
                s.current = current;
                s.search_in_title = true;
                s.title_placeholder = Some("Search agents".into());
                self.open_dialog(Dialog::select("agent", s, Size::Medium));
            }
            "agent.cycle" | "agent.cycle.reverse" => {
                let agents = self.agents();
                if agents.is_empty() {
                    return true;
                }
                let cur = self.current_agent().map(|a| a.id).unwrap_or_default();
                // A hidden current agent is not listed: moving starts from before the first (`findIndex` -1).
                let i = agents.iter().position(|a| a.id == cur).map_or(-1, |p| p as isize);
                let d = if id == "agent.cycle" { 1 } else { -1 };
                let n = agents.len() as isize;
                let next = i + d;
                let next = agents[if next < 0 { n - 1 } else if next >= n { 0 } else { next } as usize].id.clone();
                self.set_agent(&next);
            }
            "variant.cycle" => {
                let Some(info) = self.current_model_info() else { return true };
                let variants: Vec<String> = info.variants.iter().map(|v| v.id.clone()).collect();
                let next = cycle_variant(self.current_variant().as_deref(), &variants);
                if let Some(mut m) = self.current_model() {
                    self.models.set_variant(&format!("{}/{}", m.provider_id, m.id), Some(next.as_deref().unwrap_or("default")));
                    m.variant = next;
                    self.set_model(m, false);
                }
            }
            "variant.list" => {
                let Some(info) = self.current_model_info().filter(|m| !m.variants.is_empty()) else {
                    self.toast(Toast::new("info", "The current model does not support any variants.").title("No variants available"));
                    return true;
                };
                let mut opts = vec![Opt::new("Default", "default")];
                opts.extend(info.variants.iter().filter(|v| v.id != "default").map(|v| Opt::new(v.id.clone(), v.id.clone())));
                let mut s = Select::new("Select variant", opts);
                s.flat = true;
                // The new designs leave out the search in this short list.
                s.render_filter = !self.new_designs();
                s.current = Some(self.current_variant().unwrap_or_else(|| "default".into()));
                self.open_dialog(Dialog::select("variant", s, Size::Medium));
            }
            "model.cycle_recent" | "model.cycle_recent_reverse" => {
                let list = self.model_list();
                let recent: Vec<ModelRef> = self
                    .models
                    .recent
                    .iter()
                    .filter(|r| list.iter().any(|m| m.provider_id == r.provider_id && m.id == r.model_id))
                    .map(|r| ModelRef { provider_id: r.provider_id.clone(), id: r.model_id.clone(), variant: None })
                    .collect();
                self.cycle_models(recent, id.ends_with("reverse"));
            }
            "model.cycle_favorite" | "model.cycle_favorite_reverse" => {
                let fav: Vec<ModelRef> = self.models.favorite.iter().map(|r| ModelRef { provider_id: r.provider_id.clone(), id: r.model_id.clone(), variant: None }).collect();
                if fav.is_empty() {
                    self.info("Add a favorite model to use this shortcut");
                    return true;
                }
                self.cycle_models(fav, id.ends_with("reverse"));
            }
            "mcp.list" => self.open_mcp_dialog(),
            "usage.show" => self.open_usage(),
            "provider.connect" => self.open_integrations(true, None, false),
            "opencode.settings" => self.open_settings(None),
            "opencode.status" => self.open_status(),
            "opencode.update" => self.open_update(false),
            super::update::NOTIFICATION_CLICK => self.update_notification_click(),
            "opencode.debug" => self.open_debug(),
            "server.pair" | "location.reload" if id == "location.reload" => {
                self.toast(Toast::new("info", "Reloading configuration…").duration(30000));
                let c = self.client.clone();
                self.call(async move { c.location_reload().await }, |app, _| {
                    app.toast(Toast::new("success", "Configuration reloaded"));
                });
            }
            "server.pair" => self.open_pair(),
            "service.restart" => {
                let Some(service) = self.opts.service.clone() else { return false };
                self.dialogs.clear();
                self.toast(Toast::new("info", "Restarting service…").duration(30000));
                // Resolves once the replacement service is healthy; the event stream
                // reattaches through the reconnect loop.
                let c = self.client.clone();
                self.call(
                    async move {
                        let endpoint = (service.restart)().await?;
                        c.set_endpoint(&endpoint);
                        Ok(())
                    },
                    |app, _| app.toast(Toast::new("success", "Service restarted")),
                );
            }
            "theme.switch" => self.open_theme_dialog(),
            "theme.switch_mode" => {
                let other = self.themes.effective_mode().other();
                if !self.themes.supports(other) {
                    return false;
                }
                self.themes.lock = Some(other);
                self.themes.set_mode(other);
                self.config.set("theme.mode", Some(json!(other.as_str())));
                self.reload_theme();
            }
            "theme.mode.lock" => {
                if self.themes.lock.is_some() {
                    self.themes.lock = None;
                    self.config.set("theme.mode", Some(json!("system")));
                } else {
                    let m = self.themes.effective_mode();
                    self.themes.lock = Some(m);
                    self.config.set("theme.mode", Some(json!(m.as_str())));
                }
            }
            "help.show" => self.open_dialog(Dialog::new("help", Body::Help)),
            "docs.open" => {
                open_url("https://opencode.ai/docs");
                self.dialogs.clear();
            }
            "app.exit" => self.quit = true,
            "app.console" | "app.debug" => {}
            "terminal.suspend" => {
                #[cfg(unix)]
                {
                    self.suspend_requested = true;
                }
            }
            "terminal.title.toggle" => {
                let v = !self.config.terminal_title();
                self.config.set("terminal.title", Some(json!(v)));
            }
            "app.toggle.animations" => {
                let v = !self.config.animations();
                self.config.set("animations", Some(json!(v)));
            }
            "app.toggle.file_context" => {
                let v = !self.config.prompt_editor();
                self.config.set("prompt.editor", Some(json!(v)));
            }
            "app.toggle.diffwrap" => {
                let v = if self.config.diffs_wrap() == "none" { "word" } else { "none" };
                self.config.set("diffs.wrap", Some(json!(v)));
            }
            "app.toggle.paste_summary" => {
                let v = if self.config.prompt_paste() == "full" { "compact" } else { "full" };
                self.config.set("prompt.paste", Some(json!(v)));
            }
            "session.tab.close" => {
                if let Some(s) = sid {
                    let root = self.store.root(&s);
                    self.close_tab(&root);
                }
            }
            "session.tab.reopen" => {
                if let Some(t) = self.closed_tabs.pop() {
                    self.navigate(Route::Session(t));
                }
            }
            "session.tab.next" | "session.tab.previous" => {
                if self.tabs.is_empty() {
                    return false;
                }
                let cur = sid.map(|s| self.store.root(&s));
                let i = cur.and_then(|c| self.tabs.iter().position(|t| *t == c));
                let n = self.tabs.len() as isize;
                let next = match i {
                    Some(i) => (((i as isize) + if id.ends_with("next") { 1 } else { -1 }) % n + n) % n,
                    None => 0,
                };
                let t = self.tabs[next as usize].clone();
                self.navigate(Route::Session(t));
            }
            _ if id.starts_with("session.tab.select.") => {
                let n: usize = id.rsplit('.').next().and_then(|n| n.parse().ok()).unwrap_or(1);
                match self.tabs.get(n - 1).cloned() {
                    Some(t) => self.navigate(Route::Session(t)),
                    None => return false,
                }
            }
            _ if id.starts_with("session.quick_switch.") => {
                let n: usize = id.rsplit('.').next().and_then(|n| n.parse().ok()).unwrap_or(1);
                let slots = self.session_slots();
                match slots.get(n - 1).cloned() {
                    Some(t) => self.navigate(Route::Session(t)),
                    None => return false,
                }
            }
            "session.rename" => {
                let Some(s) = sid else { return false };
                match args.as_deref().map(|a| a.trim()) {
                    Some(t) if !t.is_empty() => self.rename(&s, t),
                    Some(_) => self.generate_title(&s),
                    None => {
                        let title = self.session().map(|x| x.display_title()).unwrap_or_default();
                        let mut d = Dialog::new("rename", Body::Prompt(PromptDialog::new("Rename session", "Session title", &title)));
                        d.data = json!(s);
                        self.open_dialog(d);
                    }
                }
            }
            "session.timeline" => self.open_timeline(),
            "session.find" => {
                if !self.find_available() {
                    return false;
                }
                self.find_open();
            }
            "session.fork" => self.open_fork(None),
            "session.compact" => {
                let Some(s) = sid else { return false };
                let mid = crate::util::message_id();
                let c = self.client.clone();
                let model = self.current_model();
                self.call(
                    async move {
                        if let Some(m) = model {
                            c.switch_model(&s, &m).await?;
                        }
                        c.compact(&s, &mid).await
                    },
                    |app, item| {
                        app.store.admit_local(item);
                        app.dirty = true;
                    },
                );
            }
            "session.undo" => self.undo(),
            "session.redo" => {
                let Some(s) = sid else { return false };
                if self.session().is_none_or(|x| x.revert.is_none()) {
                    return false;
                }
                self.redo(s);
            }
            "session.toggle.thinking" => {
                let v = if self.config.thinking() == "show" { "hide" } else { "show" };
                self.config.set("session.thinking", Some(json!(v)));
            }
            "session.toggle.scrollbar" => {
                let v = !self.config.session_scrollbar();
                self.config.set("session.scrollbar", Some(json!(v)));
            }
            "session.toggle.exploration_grouping" => {
                let v = if self.config.grouping() == "none" { "auto" } else { "none" };
                self.config.set("session.grouping", Some(json!(v)));
            }
            "session.compaction.toggle" => {
                let (Some(s), Some(id)) = (sid, self.shown_compaction()) else { return false };
                self.toggle_compaction(&s, &id);
            }
            "session.verbosity.cycle" => {
                let v = match self.config.verbosity() {
                    "low" => "medium",
                    "medium" => "high",
                    _ => "low",
                };
                self.config.set("session.verbosity", Some(json!(v)));
            }
            "messages.copy" => {
                let Some(s) = sid else { return false };
                self.dialogs.clear();
                match last_assistant_text(self.store.messages(&s), self.session().and_then(|x| x.revert.as_ref()).map(|r| r.message_id.as_str())) {
                    None => self.toast(Toast::new("error", "No assistant messages found")),
                    Some(t) if t.is_empty() => self.toast(Toast::new("error", "No text content found in last assistant message")),
                    Some(t) => {
                        crate::clipboard::write(&t);
                        self.toast(Toast::new("success", "Message copied to clipboard!"));
                    }
                }
            }
            "session.copy.id" => {
                let Some(s) = sid else { return false };
                self.dialogs.clear();
                crate::clipboard::write(&s);
                self.toast(Toast::new("success", "Session ID copied to clipboard!"));
            }
            "session.copy" => {
                let Some(s) = sid else { return false };
                let text = self.transcript_markdown(&s, true, true);
                crate::clipboard::write(&text);
                self.toast(Toast::new("success", "Session transcript copied to clipboard!"));
            }
            "session.export" => {
                if sid.is_none() {
                    return false;
                }
                if self.new_designs() {
                    self.export_list(crate::ui::dialog::ExportOptions::default(), "format");
                } else {
                    self.open_dialog(Dialog::new("export", Body::Export(crate::ui::dialog::ExportOptions::default())));
                }
            }
            "session.background" => {
                let Some(s) = sid else { return false };
                if !self.running() || self.autocomplete.is_some() {
                    return false;
                }
                let c = self.client.clone();
                self.call(async move { c.background(&s).await }, |_, _| {});
            }
            "session.child.first" => {
                if sid.is_none() {
                    return false;
                }
                match args.as_deref() {
                    Some(tab @ ("shell" | "subagents" | "jobs")) => self.open_composer_tab(tab),
                    _ => self.toggle_composer(),
                }
            }
            "session.queued_prompts" => self.open_queued(),
            "session.parent" => {
                let Some(p) = self.session().and_then(|s| s.parent_id.clone()) else { return false };
                self.navigate(Route::Session(p));
            }
            "session.page.up" | "session.page.down" | "session.half.page.up" | "session.half.page.down" | "session.line.up" | "session.line.down" | "session.first" | "session.last" => {
                if sid.is_none() {
                    return false;
                }
                let h = self.transcript_rect.height.max(1) as usize;
                let amount = match id {
                    "session.page.up" | "session.page.down" => h / 2,
                    "session.half.page.up" | "session.half.page.down" => h / 4,
                    "session.first" | "session.last" => usize::MAX / 4,
                    _ => 1,
                };
                if id == "session.first" {
                    if let Some(s) = sid.clone() {
                        self.fetch_older(&s);
                    }
                }
                let up = id.ends_with("up") || id == "session.first";
                self.scroll(up, amount.max(1));
            }
            "session.messages_last_user" | "session.message.next" | "session.message.previous" | "session.message.user.next" | "session.message.user.previous" => {
                if sid.is_none() {
                    return false;
                }
                self.navigate_message(id);
            }
            "session.interrupt" => return self.interrupt_key(),
            "pane.focus.left" | "pane.focus.right" => {
                let panel = self.active_panel().is_some();
                if (self.terminal_visible().is_none() && !panel) || !self.dialogs.is_empty() {
                    return false;
                }
                // A full-screen panel has no session pane beside it to focus.
                if id == "pane.focus.left" && self.panel_fullscreen() {
                    return false;
                }
                self.right_focus = id == "pane.focus.right";
                if panel {
                    self.dirty = true;
                    return true;
                }
                if self.right_focus
                    && let Some(p) = self.terminal_visible()
                    && let Some(st) = self.terminal_states.get_mut(&p)
                {
                    st.interact();
                }
            }
            "terminal.toggle" => {
                let Some(s) = sid else { return false };
                if self.active_panel().is_some() && self.terminal_visible().is_some() {
                    self.close_panel();
                }
                if self.terminal_visible().is_some() && self.active_panel().is_none() {
                    self.terminal_open = false;
                    self.right_focus = false;
                } else {
                    self.terminal_open = true;
                    let (list, selected) = self.session_terminals(&s);
                    match selected.or_else(|| list.first().and_then(|t| t.get("id").and_then(|x| x.as_str()).map(|x| x.to_string()))) {
                        Some(p) => self.select_terminal(&s, Some(&p)),
                        None => self.new_terminal(&s),
                    }
                }
            }
            "terminal.close" => {
                let Some(s) = sid else { return false };
                if self.terminal_visible().is_none() {
                    return false;
                }
                self.select_terminal(&s, None);
            }
            "terminal.select" => {
                let Some(s) = sid else { return false };
                if self.panel_fullscreen() {
                    self.close_panel();
                }
                let (list, selected) = self.session_terminals(&s);
                let mut opts: Vec<Opt> = list
                    .iter()
                    .filter_map(|t| {
                        let id = t.get("id")?.as_str()?.to_string();
                        let title = t.get("foregroundProcess").and_then(|x| x.as_str()).or(t.get("title").and_then(|x| x.as_str())).unwrap_or("Terminal").to_string();
                        Some(Opt::new(title, id))
                    })
                    .collect();
                opts.push(Opt::new("+ New terminal", "new"));
                let mut sel = Select::new("Terminals", opts);
                sel.render_filter = false;
                sel.current = selected;
                self.open_dialog(Dialog::select("terminal", sel, Size::Medium));
            }
            "session.terminal" => {
                let Some(s) = sid else { return false };
                self.terminal_open = true;
                self.new_terminal(&s);
            }
            "session.sidebar.toggle" => {
                let Some(s) = sid else { return false };
                self.terminal_open = false;
                self.right_focus = false;
                let visible = self.sidebar_visible() && self.active_panel().is_none();
                if !visible && self.active_panel().is_some() {
                    self.close_panel();
                }
                self.view(&s).sidebar_open = Some(!visible);
                self.config.set("session.sidebar", Some(json!(if visible { "hide" } else { "auto" })));
            }
            "session.aside" => {
                let Some(s) = sid else {
                    self.toast(Toast::new("warning", "Open a session first"));
                    return true;
                };
                match args.filter(|a| !a.trim().is_empty()) {
                    Some(q) => self.side_question(&s, &q),
                    None => {
                        let mut d = Dialog::new("btw", Body::Prompt(PromptDialog::new("/btw", "Ask anything", "")));
                        d.data = json!(s);
                        self.open_dialog(d);
                    }
                }
            }
            "session.cd" => self.change_directory(args.unwrap_or_default()),
            "plugins.list" => self.open_plugins(),
            "diff.open" => self.open_diff(),
            "stats.open" => self.open_stats(),
            "session.move" => self.open_worktrees_dialog(),
            "prompt.images.view" => return self.view_prompt_images(),
            "prompt.skills" => {
                let skills = self.loc().and_then(|l| l.skills.clone()).unwrap_or_default();
                let longest = skills.iter().map(|s| s.name.len()).max().unwrap_or(0);
                let opts: Vec<Opt> = skills
                    .iter()
                    .map(|s| Opt::new(format!("{:<longest$}", s.name), s.id.clone()).desc(locale::collapse_ws(s.description.as_deref().unwrap_or(""))))
                    .collect();
                let mut sel = Select::new("Skills", opts);
                // A description that clips on its row shows in full below the list (2.6.4, #71404).
                sel.clipped_description_detail = true;
                sel.empty = Some("No skills available".into());
                sel.no_match = Some("No skills found".into());
                self.open_dialog(Dialog::select("skill", sel, Size::Large));
            }
            "prompt.stash" => {
                if self.editor.is_empty() {
                    return false;
                }
                // The entry keeps shell mode; the composer goes back to normal (2.4.3). A stash that couldn't be
                // written keeps the prompt.
                if let Err(e) = self.stash.push(self.editor.info()) {
                    self.toast_error(&e);
                    return true;
                }
                self.history.reset();
                self.editor.clear();
                self.composer_reset();
                self.editor.shell = false;
            }
            "prompt.stash.pop" => match self.stash.pop() {
                Ok(Some(p)) => {
                    self.history.reset();
                    self.set_editor(&p);
                }
                Ok(None) => return false,
                Err(e) => self.toast_error(&e),
            },
            "prompt.stash.list" => self.open_stash(),
            "prompt.editor" => self.open_external_editor(),
            "prompt.clear" => {
                if self.editor.is_empty() {
                    return false;
                }
                let info = self.editor.info();
                if info.text.trim().chars().count() >= 20 || !info.pasted.is_empty() || !info.files.is_empty() || !info.agents.is_empty() {
                    self.history.append(info);
                }
                self.history.reset();
                self.editor.clear();
                self.composer_reset();
                self.autocomplete = None;
            }
            "prompt.submit" => {
                self.submit("steer");
                self.dialogs.clear();
            }
            "prompt.queue" => self.submit("queue"),
            "prompt.paste" => self.paste_clipboard(),
            _ => return false,
        }
        self.dirty = true;
        true
    }

    fn cycle_models(&mut self, list: Vec<ModelRef>, reverse: bool) {
        if list.is_empty() {
            return;
        }
        let cur = self.current_model();
        let i = cur.and_then(|c| list.iter().position(|m| m.provider_id == c.provider_id && m.id == c.id));
        let n = list.len() as isize;
        let next = match i {
            Some(i) => (((i as isize) + if reverse { -1 } else { 1 }) % n + n) % n,
            None => 0,
        };
        let m = list[next as usize].clone();
        self.set_model(m, true);
    }

    pub fn rename(&mut self, sid: &str, title: &str) {
        let c = self.client.clone();
        let s = sid.to_string();
        let t = title.to_string();
        self.spawn(async move { c.session_update(&s, json!({ "title": t })).await }, |app, r| {
            if let Err(e) = r {
                app.toast(Toast::new("error", format!("Failed to rename session: {}", crate::api::error_message(&e))));
            }
        });
    }

    /// `data.session.title.generate` (`context/data.tsx`): `/rename` without a title asks the server for a new one.
    /// The session stays pending (its tab title shimmers) until the renamed session is synced here, since the
    /// HTTP answer can beat the rename event.
    pub fn generate_title(&mut self, sid: &str) {
        if !self.title_generating.insert(sid.to_string()) {
            return;
        }
        let c = self.client.clone();
        let s = sid.to_string();
        self.spawn(
            async move {
                c.session_update(&s, json!({ "title": "" })).await?;
                c.session_get(&s).await
            },
            {
                let sid = sid.to_string();
                move |app, r| {
                    app.title_generating.remove(&sid);
                    match r {
                        Ok(info) => app.store.remember(info),
                        Err(e) => app.toast_error(&e),
                    }
                    app.dirty = true;
                }
            },
        );
    }

    pub fn transcript_markdown(&self, sid: &str, thinking: bool, tools: bool) -> String {
        let Some(s) = self.store.session(sid) else { return String::new() };
        let mut body = Vec::new();
        for m in self.store.messages(sid) {
            match m.kind.as_str() {
                "user" => body.push(format!("## User\n\n{}", m.text_str())),
                "shell" => body.push(format!("## Shell\n\n```\n$ {}\n{}\n```", m.command.as_deref().unwrap_or(""), m.output.as_ref().map(|o| o.output.as_str()).unwrap_or(""))),
                "assistant" => {
                    let mut parts = Vec::new();
                    for c in &m.content {
                        match c {
                            Content::Text { text, .. } => parts.push(text.clone()),
                            Content::Reasoning { text, .. } if thinking => parts.push(format!("_Thinking:_\n\n{text}")),
                            Content::Tool(t) if tools => {
                                let input = match &t.state.input {
                                    Value::String(s) => s.clone(),
                                    v => serde_json::to_string_pretty(v).unwrap_or_default(),
                                };
                                let output = if t.state.status == "error" {
                                    t.state.error.as_ref().map(|e| e.message.clone()).unwrap_or_default()
                                } else {
                                    crate::ui::transcript::tool_output(t).unwrap_or_default()
                                };
                                parts.push(format!("**Tool: {}**\n\n**Input:**\n```json\n{input}\n```\n\n{output}", t.name));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        body.push(format!("## Assistant\n\n{}", parts.join("\n\n")));
                    }
                }
                _ => {}
            }
        }
        let fmt = |ms: i64| {
            use chrono::{Local, TimeZone};
            Local.timestamp_millis_opt(ms).single().map(|d| d.format("%-m/%-d/%Y, %-I:%M:%S %p").to_string()).unwrap_or_default()
        };
        format!(
            "# {}\n\n**Session ID:** {}\n**Created:** {}\n**Updated:** {}\n\n---\n\n{}\n",
            s.display_title(),
            s.id,
            fmt(s.time.created),
            fmt(s.time.updated),
            body.join("\n\n---\n\n")
        )
    }

    /// Export flow (`DialogExportOptions` → copy or a file in the working directory → `DialogExportResult`).
    /// `DialogExportOptions` under the new designs: a list of values (↑/↓ moves, ←/→ or space changes), `copy c` and
    /// `save to file enter` in the footer. `focus` is the selected row.
    pub(super) fn export_list(&mut self, o: crate::ui::dialog::ExportOptions, focus: &str) {
        let include = |v: bool| (if v { "include" } else { "exclude" }).to_string();
        let row = |title: &str, value: &str, shown: String| {
            let mut opt = Opt::new(title, value);
            opt.choice = Some((shown, false));
            opt
        };
        let mut opts = vec![
            row("Format", "format", (if o.json { "json" } else { "markdown" }).into()),
            row("Location", "location", (if o.temp { "temp" } else { "project" }).into()),
        ];
        if o.json {
            opts.push(row("Sanitize", "sanitize", (if o.sanitize { "on" } else { "off" }).into()).cat("Options"));
        } else {
            opts.push(row("Thinking", "thinking", include(o.thinking)).cat("Options"));
            opts.push(row("Tools", "tools", include(o.tools)).cat("Options"));
        }
        let mut s = Select::new("Export session", opts);
        s.render_filter = false;
        s.actions = vec![
            Action { id: "key:c".into(), title: "copy".into(), right: false, disabled: false, hidden: false, no_selection: true, primary: Some(true) },
            Action::key("left"),
            Action::key("right"),
            Action::key("space"),
        ];
        s.hints_right = vec![("save to file".into(), "enter".into())];
        s.hints_right_primary = true;
        if let Some(i) = s.visible().iter().position(|i| s.options[*i].value == focus) {
            s.selected = i;
        }
        let mut d = Dialog::select("export-list", s, Size::Medium);
        d.data = serde_json::to_value(&o).unwrap_or_default();
        if self.dialogs.last().is_some_and(|d| d.purpose == "export-list") {
            self.dialogs.pop();
        }
        self.open_dialog(d);
    }

    /// Change the selected export option (`←`/`→`/space).
    pub(super) fn export_list_change(&mut self, row: &str) {
        let Some(d) = self.dialogs.last() else { return };
        let mut o: crate::ui::dialog::ExportOptions = serde_json::from_value(d.data.clone()).unwrap_or_default();
        match row {
            "format" => o.json = !o.json,
            "location" => o.temp = !o.temp,
            "thinking" => o.thinking = !o.thinking,
            "tools" => o.tools = !o.tools,
            "sanitize" => o.sanitize = !o.sanitize,
            _ => return,
        }
        self.export_list(o, row);
    }

    pub fn export_session(&mut self, opts: crate::ui::dialog::ExportOptions, copy: bool) {
        let Some(sid) = self.session_id().map(|s| s.to_string()) else { return };
        self.dialogs.clear();
        let done = move |app: &mut App, text: String, ext: &str| {
            if copy {
                app.copy(&text, "Copied to clipboard");
                return;
            }
            // 2.2.7 (#62253): saved in the working directory, `session-<uuid>.<md|json>`; the new designs can pick
            // the temporary directory.
            let dir = if opts.temp { std::env::temp_dir() } else { std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")) };
            let path = export_path(&dir, ext);
            let written = path.parent().map(std::fs::create_dir_all).unwrap_or(Ok(())).and_then(|_| std::fs::write(&path, text));
            match written {
                Ok(_) => {
                    let path = path.to_string_lossy().to_string();
                    let mut d = Dialog::text("export-result", export_result(app, &path, false));
                    d.data = json!({ "path": path });
                    app.open_dialog(d);
                }
                Err(e) => app.toast(Toast::new("error", e.to_string())),
            }
        };
        if opts.json {
            let c = self.client.clone();
            let sanitize = opts.sanitize;
            self.call(async move { c.export(&sid, sanitize).await }, move |app, v| {
                let text = serde_json::to_string_pretty(&v).unwrap_or_default();
                done(app, text, "json");
            });
        } else {
            let text = self.transcript_markdown(&sid, opts.thinking, opts.tools);
            done(self, text, "md");
        }
    }

    fn side_question(&mut self, sid: &str, question: &str) {
        // session.generate exposes the session's tools but runs no tool loop, so a
        // tool call would surface as an empty answer.
        const INSTRUCTIONS: &str = "The user is asking a quick side question about the conversation so far. Answer directly and concisely in markdown from what you already know. Do not call any tools and do not take any actions.";
        let c = self.client.clone();
        let s = sid.to_string();
        let q = question.to_string();
        let prompt = format!("{INSTRUCTIONS}\n\n{q}");
        self.call(async move { c.generate(&s, &prompt).await }, move |app, text| {
            let text = text.trim().to_string();
            let d = btw_answer(app, &q, &text, false);
            app.open_dialog(d);
        });
    }

    fn change_directory(&mut self, input: String) {
        let input = input.trim().to_string();
        if input.is_empty() {
            self.toast(Toast::new("error", "Directory is required"));
            return;
        }
        let base = self.location_dir();
        let dir = if let Some(rest) = input.strip_prefix("~") {
            format!("{}{}", oc_util::global::os_home().to_string_lossy(), rest)
        } else if input.starts_with('/') {
            input.clone()
        } else {
            format!("{}/{}", base.trim_end_matches('/'), input)
        };
        let dir = oc_util::fs::canonicalize(&dir).map(|p| p.to_string_lossy().to_string()).unwrap_or(dir);
        let c = self.client.clone();
        match self.session_id().map(|s| s.to_string()) {
            Some(s) => {
                let d = dir.clone();
                self.spawn(async move { c.session_move(&s, &d).await }, |app, r| {
                    if let Err(e) = r {
                        app.toast(Toast::new("error", crate::api::error_message(&e)).title("Failed to change directory"));
                    }
                });
            }
            None => {
                let d = dir.clone();
                self.spawn(async move { c.location_get(Some(&d)).await }, |app, r| match r {
                    Ok(info) => {
                        app.opts.directory = info.directory.clone();
                        app.client.directory = info.directory.clone();
                        app.store.directory = info.directory.clone();
                        let d = info.directory.clone();
                        app.store.location_mut(&d).info = Some(info);
                        app.sync_location();
                    }
                    Err(e) => app.toast(Toast::new("error", crate::api::error_message(&e)).title("Failed to change directory")),
                });
            }
        }
    }

    fn open_external_editor(&mut self) {
        self.editor_requested = true;
    }

    fn paste_clipboard(&mut self) {
        if let Some(png) = crate::clipboard::read_png() {
            let label = self.editor.next_attachment_label("Image");
            self.editor.insert_chip(&label, crate::ui::prompt::ChipKind::Paste, json!({ "uri": format!("data:image/png;base64,{png}"), "name": "clipboard" }), true);
            return;
        }
        match crate::clipboard::read_text_checked() {
            Ok(Some(text)) => self.paste(&text),
            Ok(None) => {}
            // 2.2.7: a clipboard that cannot be read says so instead of doing nothing.
            Err(message) => self.toast(Toast::new("error", message)),
        }
    }

    // ---- dialogs -----------------------------------------------------------

    pub fn open_palette(&mut self) {
        let kb = &self.keybinds;
        let cmds: Vec<Cmd> = self.commands().into_iter().filter(|c| c.palette && c.id != "command.palette.show").collect();
        let mut opts: Vec<Opt> = Vec::new();
        for c in cmds.iter().filter(|c| c.suggested) {
            let mut o = Opt::new(c.title.clone(), format!("suggested:{}", c.id)).cat("Suggested");
            o.footer = Some(kb.shortcut_all(&c.id)).filter(|f| !f.is_empty());
            o.description = c.description.clone();
            opts.push(o);
        }
        for c in &cmds {
            let mut o = Opt::new(c.title.clone(), c.id.clone()).cat(c.group);
            let footer = kb.shortcut_all(&c.id);
            o.footer = Some(footer.clone()).filter(|f| !f.is_empty());
            o.description = c.description.clone();
            o.search_text = Some(format!("{} {}", c.id, c.description.clone().unwrap_or_default()));
            o.search_footer = Some(if footer.is_empty() { c.group.to_string() } else { format!("{} · {footer}", c.group) });
            opts.push(o);
        }
        for (cat, title, path, _, _, _) in settings() {
            let mut o = Opt::new(title, format!("setting:{path}")).cat(cat);
            o.search_footer = Some(format!("Settings · {cat}"));
            o.search_text = Some(setting_keywords(path).into());
            o.disabled = true;
            opts.push(o);
        }
        let mut s = Select::new("Commands", opts);
        s.flat = true;
        s.threshold = 0.7;
        s.search_in_title = true;
        s.title_placeholder = Some("Search commands".into());
        self.palette_session = Default::default();
        self.open_dialog(Dialog::select("palette", s, Size::Medium));
    }

    /// `useConnected`: `hasConnectedProvider` over the location's integrations, providers and models (each empty
    /// until loaded).
    pub fn has_connected_provider(&self) -> bool {
        let Some(l) = self.loc() else { return false };
        super::integration::has_connected_provider(
            l.integrations.as_deref().unwrap_or_default(),
            l.providers.as_deref().unwrap_or_default(),
            l.models.as_deref().unwrap_or_default(),
        )
    }

    /// Open the model picker (`DialogModel`). Since 2.2.7 it has no usage action and does not reload the limits.
    /// With `integration` (2.4.3, after connecting one) it lists only the models of that integration's providers,
    /// such as OpenCode's workspace models and OpenCode Go, under the integration's name.
    pub fn open_model_dialog(&mut self, integration: Option<String>) {
        let priority: Vec<String> = self.models.favorite.iter().map(|f| format!("{}/{}", f.provider_id, f.model_id)).collect();
        // Right after a sign-in, some providers are still discovering their models, such as a LiteLLM proxy's
        // deployments, so an empty list says it is loading for a while before saying it is empty. A gateway gets its
        // provider only once it has discovered them, so an integration still without one by then lists every model
        // (2.6.4, #70165 #71258).
        self.model_discovering = None;
        if let Some(id) = integration.clone() {
            static WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let wait = WAITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.model_discovering = Some((id.clone(), wait));
            self.spawn(
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(DISCOVERY_WAIT_MS)).await;
                    Ok(())
                },
                move |app, _: anyhow::Result<()>| app.model_discovery_ended(&id, wait),
            );
        }
        self.model_dialog(integration, priority);
    }

    /// The wait for a sign-in's models is over: an empty list now says so, and an integration still without a
    /// provider lists every model.
    pub fn model_discovery_ended(&mut self, id: &str, wait: u64) {
        if self.model_discovering.as_ref().is_none_or(|(i, n)| i != id || *n != wait) {
            return;
        }
        self.model_discovering = None;
        let served = self.providers().iter().any(|p| p.integration_id.as_deref() == Some(id) || p.id == id);
        let shown = self.dialogs.last().is_some_and(|d| d.purpose == "model" && d.data.get("provider").and_then(Value::as_str) == Some(id));
        if shown {
            self.refresh_model_dialog(if served { Some(id.to_string()) } else { None });
        }
    }

    /// Rebuild the open model picker, keeping its search and selection: when a favorite changes, the location's models
    /// or providers arrive, or the wait for a sign-in's models ends. `provider` replaces the integration it lists.
    pub fn refresh_model_dialog(&mut self, provider: Option<String>) {
        let Some(d) = self.dialogs.last().filter(|d| d.purpose == "model") else { return };
        let priority: Vec<String> = serde_json::from_value(d.data["priority"].clone()).unwrap_or_default();
        let (filter, selected) = self.dialogs.last_mut().and_then(|d| d.sel()).map(|s| (s.filter.clone(), s.selected_value())).unwrap_or_default();
        self.model_dialog(provider, priority);
        if let Some(sel) = self.dialogs.last_mut().and_then(|d| d.sel()) {
            if !filter.is_empty() {
                sel.set_filter(filter.clone());
            }
            if let Some(v) = selected
                && let Some(i) = sel.visible().iter().position(|i| sel.options[*i].value == v)
            {
                sel.selected = i;
            }
        }
        if !filter.is_empty() {
            self.dialog_outcome(Outcome::Filter(filter));
        }
        self.model_favorite_title();
    }

    /// "Loading models…" while the picker waits for a sign-in's models.
    fn model_loading(&self, provider: Option<&str>, s: &mut Select) {
        if provider.is_some() && self.model_discovering.as_ref().map(|(i, _)| i.as_str()) == provider {
            s.empty = Some("Loading models…".into());
        }
    }

    /// The picker's models: not deprecated and, with an integration, of one of its providers.
    fn picker_models(&self, integration: Option<&str>) -> Vec<ModelInfo> {
        let providers = self.providers();
        self.model_list()
            .into_iter()
            .filter(|m| m.status != "deprecated")
            .filter(|m| {
                integration.is_none_or(|i| {
                    m.provider_id == i || providers.iter().any(|p| p.id == m.provider_id && p.integration_id.as_deref() == Some(i))
                })
            })
            .collect()
    }

    /// The picker's title: the integration's name, else "Select model".
    fn picker_title(&self, integration: Option<&str>) -> String {
        let dir = self.location_dir();
        integration
            .and_then(|i| {
                let list = self.store.locations.get(&dir).and_then(|l| l.integrations.clone()).unwrap_or_default();
                list.iter().find(|x| x.get("id").and_then(Value::as_str) == Some(i)).and_then(|x| x.get("name")?.as_str().map(str::to_string))
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Select model".into())
    }

    /// `DialogModel` (legacy layout): Favorites and Recent sections while not searching, then every
    /// model in the server's order (grouped by provider when connected, free first). Without a connection the flat
    /// list puts the favorites of `priority` (the snapshot taken when the picker opened) first.
    pub(super) fn model_dialog(&mut self, provider: Option<String>, priority: Vec<String>) {
        if self.new_designs() {
            return self.model_dialog_nd(provider, priority);
        }
        let models: Vec<ModelInfo> = self.picker_models(provider.as_deref());
        let providers = self.providers();
        let pname = |id: &str| providers.iter().find(|p| p.id == id).map(|p| p.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| id.to_string());
        let connected = self.has_connected_provider();
        let show_extra = connected && provider.is_none();
        let key = |m: &ModelInfo| format!("{}/{}", m.provider_id, m.id);
        let mut opts: Vec<Opt> = Vec::new();
        let mut sectioned: Vec<String> = Vec::new();
        if show_extra {
            let favorites = self.models.favorite.clone();
            for f in &favorites {
                if let Some(m) = models.iter().find(|m| m.provider_id == f.provider_id && m.id == f.model_id) {
                    let mut o = Opt::new(m.name.clone(), format!("section:{}", key(m))).cat("Favorites").desc(pname(&m.provider_id));
                    if m.free() {
                        o.footer = Some("Free".into());
                    }
                    opts.push(o);
                    sectioned.push(key(m));
                }
            }
            for r in &self.models.recent {
                if favorites.iter().any(|f| f.provider_id == r.provider_id && f.model_id == r.model_id) {
                    continue;
                }
                if let Some(m) = models.iter().find(|m| m.provider_id == r.provider_id && m.id == r.model_id) {
                    let mut o = Opt::new(m.name.clone(), format!("section:{}", key(m))).cat("Recent").desc(pname(&m.provider_id));
                    if m.free() {
                        o.footer = Some("Free".into());
                    }
                    opts.push(o);
                    sectioned.push(key(m));
                }
            }
        }
        // `sortModelOptions`: a stable sort keeping the server's order within each group.
        let mut rest: Vec<&ModelInfo> = models.iter().collect();
        rest.sort_by(|a, b| {
            let grouped = if connected {
                (b.provider_id == "opencode-go").cmp(&(a.provider_id == "opencode-go")).then((b.provider_id == "opencode").cmp(&(a.provider_id == "opencode"))).then(locale::compare(&pname(&a.provider_id), &pname(&b.provider_id)))
            } else {
                std::cmp::Ordering::Equal
            };
            grouped.then(b.free().cmp(&a.free()))
        });
        if !connected {
            // `prioritizeFavorites`: a stable sort, favorites (as of opening) first.
            rest.sort_by_key(|m| !priority.contains(&key(m)));
        }
        for m in rest {
            let mut o = Opt::new(m.name.clone(), key(m));
            if connected {
                o.category = Some(pname(&m.provider_id));
            }
            if self.models.is_favorite(&m.provider_id, &m.id) {
                o.description = Some("(Favorite)".into());
            }
            if m.free() {
                o.footer = Some("Free".into());
            }
            // Shown in a section above; the full list holds it again only while searching.
            o.disabled = sectioned.contains(&key(m));
            opts.push(o);
        }
        let title = self.picker_title(provider.as_deref());
        let mut s = Select::new(title, opts);
        s.flat = true;
        self.model_loading(provider.as_deref(), &mut s);
        s.current = self.current_model().map(|m| format!("{}/{}", m.provider_id, m.id));
        s.actions = vec![
            Action::new("model.dialog.provider", if connected { "Connect an integration" } else { "View all integrations" }).dialog_level(),
            Action::new("model.dialog.favorite", "Favorite"),
        ];
        let mut d = Dialog::select("model", s, Size::Medium);
        d.data = json!({ "provider": provider, "priority": priority });
        self.open_dialog(d);
    }

    /// `DialogModel` under the new designs: `*` marks favorites (the price moves to the detail), the Favorites
    /// section keeps the favorites of `priority` (as of opening) so favoriting does not reorder the list, OpenCode's
    /// free models get a "Free" group at the end, actions read in lowercase and the favorite action follows the
    /// selection. Without a connected provider (and no provider asked for) it is the "Free models" picker.
    fn model_dialog_nd(&mut self, provider: Option<String>, priority: Vec<String>) {
        let connected = self.has_connected_provider();
        if !connected && provider.is_none() {
            return self.free_models_dialog(priority);
        }
        let models: Vec<ModelInfo> = self.picker_models(provider.as_deref());
        let providers = self.providers();
        let pname = |id: &str| providers.iter().find(|p| p.id == id).map(|p| p.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| id.to_string());
        let show_extra = connected && provider.is_none();
        let key = |m: &ModelInfo| format!("{}/{}", m.provider_id, m.id);
        let t = self.theme().dialog().clone();
        let marker = |o: &mut Opt, favorite: bool| {
            if favorite {
                o.footer = Some("*".into());
                o.footer_color = Some(t.text.formfield.selected);
                o.footer_fixed = true;
            }
        };
        let mut opts: Vec<Opt> = Vec::new();
        let mut sectioned: Vec<String> = Vec::new();
        let mut names = serde_json::Map::new();
        if show_extra {
            for f in &priority {
                if let Some(m) = models.iter().find(|m| key(m) == *f) {
                    let mut o = Opt::new(m.name.clone(), format!("section:{}", key(m))).cat("Favorites").desc(pname(&m.provider_id));
                    marker(&mut o, self.models.is_favorite(&m.provider_id, &m.id));
                    opts.push(o);
                    sectioned.push(key(m));
                }
            }
            for r in &self.models.recent {
                let k = format!("{}/{}", r.provider_id, r.model_id);
                if priority.contains(&k) {
                    continue;
                }
                if let Some(m) = models.iter().find(|m| key(m) == k) {
                    let mut o = Opt::new(m.name.clone(), format!("section:{}", key(m))).cat("Recent").desc(pname(&m.provider_id));
                    marker(&mut o, self.models.is_favorite(&m.provider_id, &m.id));
                    opts.push(o);
                    sectioned.push(key(m));
                }
            }
        }
        let mut rest: Vec<&ModelInfo> = models.iter().collect();
        rest.sort_by(|a, b| {
            (b.provider_id == "opencode-go")
                .cmp(&(a.provider_id == "opencode-go"))
                .then((b.provider_id == "opencode").cmp(&(a.provider_id == "opencode")))
                .then(locale::compare(&pname(&a.provider_id), &pname(&b.provider_id)))
                .then(b.free().cmp(&a.free()))
        });
        // OpenCode's own free models get their own group at the end instead of joining "OpenCode".
        let free_group = |m: &ModelInfo| provider.is_none() && m.provider_id == "opencode" && m.free();
        let (paid, free): (Vec<&ModelInfo>, Vec<&ModelInfo>) = rest.into_iter().partition(|m| !free_group(m));
        for m in paid.into_iter().chain(free) {
            let mut o = Opt::new(m.name.clone(), key(m));
            o.category = Some(if free_group(m) { "Free".into() } else { pname(&m.provider_id) });
            marker(&mut o, self.models.is_favorite(&m.provider_id, &m.id));
            o.disabled = sectioned.contains(&key(m));
            names.insert(key(m), json!(pname(&m.provider_id)));
            opts.push(o);
        }
        let title = self.picker_title(provider.as_deref());
        let mut s = Select::new(title, opts);
        s.flat = true;
        s.search_in_title = true;
        s.title_placeholder = Some("Search models".into());
        self.model_loading(provider.as_deref(), &mut s);
        s.current = self.current_model().map(|m| format!("{}/{}", m.provider_id, m.id));
        s.actions = vec![
            Action::new("model.dialog.provider", if connected { "connect integration" } else { "view all integrations" }).dialog_level(),
            Action::new("model.dialog.favorite", "favorite"),
        ];
        let mut d = Dialog::select("model", s, Size::Medium);
        d.data = json!({ "provider": provider, "priority": priority, "names": names });
        self.open_dialog(d);
        self.model_favorite_title();
    }

    /// `DialogFreeModels`: the free models (favorites as of opening first, then the most recently used, then the
    /// server's order), each with its input modalities, context window and reasoning support below the list.
    fn free_models_dialog(&mut self, priority: Vec<String>) {
        let t = self.theme().dialog().clone();
        let key = |m: &ModelInfo| format!("{}/{}", m.provider_id, m.id);
        let recent: Vec<String> = self.models.recent.iter().map(|r| format!("{}/{}", r.provider_id, r.model_id)).collect();
        let mut models: Vec<ModelInfo> = self.model_list().into_iter().filter(|m| m.status != "deprecated" && m.free()).collect();
        models.sort_by_key(|m| recent.iter().position(|r| *r == key(m)).unwrap_or(usize::MAX));
        models.sort_by_key(|m| !priority.contains(&key(m)));
        let opts = models
            .iter()
            .map(|m| {
                let mut o = Opt::new(m.name.clone(), key(m));
                if self.models.is_favorite(&m.provider_id, &m.id) {
                    o.footer = Some("*".into());
                    o.footer_color = Some(t.text.formfield.selected);
                    o.footer_fixed = true;
                }
                o.detail = Some(crate::ui::dialog::Detail::Lines(vec![model_facts(m, &t)]));
                o
            })
            .collect();
        let mut s = Select::new("Free models", opts);
        s.description = Some("Connect a provider for access to more models".into());
        s.flat = true;
        s.current = self.current_model().map(|m| format!("{}/{}", m.provider_id, m.id));
        s.actions = vec![
            Action::new("model.dialog.provider", "connect provider").dialog_level(),
            Action::new("model.dialog.favorite", "favorite"),
        ];
        let mut d = Dialog::select("model", s, Size::Medium);
        d.data = json!({ "provider": null, "priority": priority, "free": true });
        self.open_dialog(d);
        self.model_favorite_title();
    }

    /// Under the new designs the favorite action names what it does to the selected model.
    pub(super) fn model_favorite_title(&mut self) {
        if !self.new_designs() {
            return;
        }
        let selected = self.dialogs.last_mut().filter(|d| d.purpose == "model").and_then(|d| d.sel()).and_then(|s| s.selected_value());
        let favorite = selected
            .as_deref()
            .map(|v| v.strip_prefix("section:").unwrap_or(v))
            .and_then(|v| v.split_once('/'))
            .is_some_and(|(p, m)| self.models.is_favorite(p, m));
        if let Some(sel) = self.dialogs.last_mut().filter(|d| d.purpose == "model").and_then(|d| d.sel())
            && let Some(a) = sel.actions.iter_mut().find(|a| a.id == "model.dialog.favorite")
        {
            a.title = (if favorite { "unfavorite" } else { "favorite" }).into();
        }
    }

    pub fn open_theme_dialog(&mut self) {
        self.theme_dialog(false);
    }

    /// `DialogThemeList`; `from_settings` (the new designs' Settings opens it on enter): escape and a pick return
    /// to Settings instead of closing every dialog.
    pub(super) fn theme_dialog(&mut self, from_settings: bool) {
        let names = self.themes.names();
        let opts: Vec<Opt> = names.iter().map(|n| Opt::new(n.clone(), n.clone())).collect();
        let mut s = Select::new("Themes", opts);
        s.current = Some(self.themes.active.clone());
        s.search_in_title = true;
        s.title_placeholder = Some("Search themes".into());
        s.can_back = from_settings;
        self.theme_preview_initial = Some(self.themes.active.clone());
        let mut d = Dialog::select("theme", s, Size::Medium);
        if from_settings {
            d.data = json!({ "settings": true });
        }
        self.open_dialog(d);
    }

    pub fn open_settings(&mut self, focus: Option<&str>) {
        let nd = self.new_designs();
        let mut opts = Vec::new();
        for (cat, title, path, values, labels, default) in settings() {
            let value = self.config.get(path).cloned().unwrap_or(default);
            let footer = if path == "theme.name" {
                self.themes.active.clone()
            } else if path == "scroll.speed" {
                format!("{:.2}", value.as_f64().unwrap_or(3.0))
            } else if path == "leader.timeout" {
                format!("{} ms", value.as_f64().unwrap_or(2000.0) as i64)
            } else if path == "attention.volume" {
                format!("{}%", (value.as_f64().unwrap_or(0.4) * 100.0).round() as i64)
            } else if let Some(i) = values.iter().position(|v| *v == value) {
                labels.get(i).map(|s| s.to_string()).unwrap_or_else(|| value.as_str().map(|s| s.to_string()).unwrap_or_else(|| value.to_string()))
            } else {
                value.as_str().map(|s| s.to_string()).unwrap_or_else(|| value.to_string())
            };
            let mut o = Opt::new(title, path).cat(cat);
            o.search_text = Some(setting_keywords(path).into());
            if nd {
                // `DialogSelectChoice`: Theme opens the theme list on enter, the others cycle.
                o.choice = Some((footer, path == "theme.name"));
                o.detail = Some(crate::ui::dialog::Detail::Text(setting_description(path).into()));
            } else {
                o.footer = Some(footer);
            }
            opts.push(o);
        }
        let focus = focus.unwrap_or("theme.name").to_string();
        let mut s = Select::new("Settings", opts);
        s.threshold = 0.7;
        s.actions = vec![
            Action::key("left"),
            Action::key("right"),
        ];
        if nd {
            // The opening setting is focused without the current-item marker.
            s.search_in_title = true;
            s.title_placeholder = Some("Search settings".into());
            if let Some(i) = s.visible().iter().position(|i| s.options[*i].value == focus) {
                s.selected = i;
                s.center = true;
            }
        } else {
            s.current = Some(focus);
            s.hints = vec![("change".into(), "←/→".into())];
        }
        let mut d = Dialog::select("settings", s, Size::Medium);
        if let Some(sel) = d.sel() {
            sel.focus_current_option();
        }
        self.open_dialog(d);
    }

    /// Step a setting value (`left`/`right`).
    pub fn change_setting(&mut self, path: &str, dir: i64) {
        let Some((_, _, _, values, _, default)) = settings().into_iter().find(|s| s.2 == path) else { return };
        let current = self.config.get(path).cloned().unwrap_or(default);
        let next = match path {
            "theme.name" => {
                let names = self.themes.names();
                let i = names.iter().position(|n| *n == self.themes.active).unwrap_or(0) as i64;
                let n = names.len() as i64;
                let name = names[(((i + dir) % n + n) % n) as usize].clone();
                self.set_theme(&name, true);
                return;
            }
            "scroll.speed" => json!(((current.as_f64().unwrap_or(3.0) + 0.25 * dir as f64).clamp(0.25, 10.0) * 100.0).round() / 100.0),
            "leader.timeout" => json!((current.as_f64().unwrap_or(2000.0) as i64 + 250 * dir).clamp(250, 10000)),
            "attention.volume" => json!(((current.as_f64().unwrap_or(0.4) + 0.1 * dir as f64).clamp(0.0, 1.0) * 10.0).round() / 10.0),
            _ => {
                let i = values.iter().position(|v| *v == current).unwrap_or(0) as i64;
                let n = values.len() as i64;
                values[(((i + dir) % n + n) % n) as usize].clone()
            }
        };
        self.config.set(path, Some(next.clone()));
        if path == "theme.mode" {
            let mode = next.as_str().unwrap_or("system");
            self.themes.lock = crate::theme::Mode::parse(mode);
            if let Some(m) = self.themes.lock {
                self.themes.set_mode(m);
            }
            self.reload_theme();
        }
        if path == "leader.timeout" {
            self.keybinds = self.config.keybinds();
        }
        if path == "session.permissions" {
            self.autoaccept = next == json!("autoaccept");
        }
        // Rebuild the settings dialog keeping the search and the selection (under the new designs the scroll too:
        // `preserveSelection`).
        let nd = self.new_designs();
        let kept = self.dialogs.last_mut().and_then(|d| d.sel().map(|s| (s.filter.clone(), s.selected, s.scroll)));
        self.open_settings(Some(path));
        if let (Some(sel), Some((filter, i, scroll))) = (self.dialogs.last_mut().and_then(|d| d.sel()), kept) {
            sel.filter = filter;
            sel.selected = i;
            if nd {
                sel.scroll = scroll;
                sel.center = false;
            }
        }
    }

    fn timeline_options(&self, sid: &str) -> Vec<Opt> {
        self.store
            .messages(sid)
            .iter()
            .rev()
            .filter(|m| m.kind == "user")
            .map(|m| Opt::new(m.text_str().replace('\n', " "), m.id.clone()).foot(locale::time(m.time.created)))
            .collect()
    }

    fn open_timeline(&mut self) {
        let Some(sid) = self.session_id().map(|s| s.to_string()) else { return };
        let mut s = Select::new("Timeline", self.timeline_options(&sid));
        s.search_in_title = true;
        s.title_placeholder = Some("Search timeline".into());
        let mut d = Dialog::select("timeline", s, Size::Large);
        // The timeline reads the rest of the session's history, page by page, while it is open (2.6.4, #71385).
        d.data = json!({ "session": sid, "loading": self.store.has_older(&sid) });
        self.open_dialog(d);
        self.refresh_timeline();
        self.timeline_load();
    }

    /// The open timeline's session while it still loads older history.
    fn timeline_loading(&self) -> Option<(String, bool)> {
        let d = self.dialogs.last().filter(|d| d.purpose == "timeline")?;
        if d.data.get("loading") != Some(&Value::Bool(true)) {
            return None;
        }
        let sid = d.data.get("session")?.as_str()?.to_string();
        Some((sid, d.data.get("reading") == Some(&Value::Bool(true))))
    }

    /// Read the next older page for the open timeline (`loadMore({ all: true })`); each page refreshes the list and
    /// asks for the next, until none is left or the timeline closes. A page another read has in flight is waited for
    /// (`tick` calls this again).
    pub fn timeline_load(&mut self) {
        let Some((sid, false)) = self.timeline_loading() else { return };
        let Some(cursor) = self.store.take_older_cursor(&sid) else {
            if !self.store.has_older(&sid) {
                self.timeline_set(false, false);
            }
            return;
        };
        self.timeline_set(true, true);
        let c = self.client.clone();
        let from = cursor.clone();
        let started = self.store.deletion_epoch;
        let owner = sid.clone();
        self.spawn(async move { c.messages_refs(&sid, 100, Some(&cursor.cursor)).await.map(|p| (sid, p)) }, move |app, r| {
            match r {
                Ok((sid, page)) => {
                    if !app.store.deleted_since(&sid, started) {
                        let msgs: Vec<Message> = page.data.into_iter().filter_map(Message::from_value).collect();
                        app.store.prepend_page(&sid, &from, msgs, page.cursor.next);
                    }
                    let more = app.store.has_older(&sid);
                    app.timeline_set(more, false);
                    app.refresh_timeline();
                    app.timeline_load();
                }
                Err(e) => {
                    // The cursor goes back so a later scroll or timeline can read the page again.
                    app.store.restore_older_cursor(&owner, &from);
                    if app.timeline_loading().is_some() {
                        app.toast_error(&e);
                    }
                    app.timeline_set(false, false);
                    app.refresh_timeline();
                }
            }
            app.dirty = true;
        });
    }

    fn timeline_set(&mut self, loading: bool, reading: bool) {
        if let Some(d) = self.dialogs.last_mut().filter(|d| d.purpose == "timeline") {
            d.data["loading"] = json!(loading);
            d.data["reading"] = json!(reading);
        }
        self.refresh_timeline();
    }

    /// The timeline's options again, keeping the selected prompt (`preserveSelection`), and its loading status.
    pub fn refresh_timeline(&mut self) {
        let Some(d) = self.dialogs.last().filter(|d| d.purpose == "timeline") else { return };
        let Some(sid) = d.data.get("session").and_then(|s| s.as_str()).map(str::to_string) else { return };
        let loading = d.data.get("loading") == Some(&Value::Bool(true));
        let opts = self.timeline_options(&sid);
        let muted = self.theme().dialog().text.muted;
        let Some(sel) = self.dialogs.last_mut().and_then(|d| d.sel()) else { return };
        let selected = sel.selected_value();
        let any = !opts.is_empty();
        sel.options = opts;
        if let Some(i) = selected.and_then(|v| sel.visible().iter().position(|i| sel.options[*i].value == v)) {
            sel.selected = i;
        } else {
            sel.selected = sel.selected.min(sel.visible().len().saturating_sub(1));
        }
        const LOADING: &str = "Loading session history…";
        sel.footer_text = (loading && any).then(|| (LOADING.to_string(), muted));
        sel.empty = loading.then(|| LOADING.to_string());
        sel.no_match = loading.then(|| if any { "No matches yet…".to_string() } else { LOADING.to_string() });
        self.dirty = true;
    }

    pub fn open_fork(&mut self, message: Option<String>) {
        let Some(sid) = self.session_id().map(|s| s.to_string()) else { return };
        if let Some(m) = message {
            self.fork(&sid, Some(m));
            return;
        }
        let mut opts = vec![Opt::new("Full session", "full")];
        opts.extend(self.store.messages(&sid).iter().rev().filter(|m| m.kind == "user").map(|m| Opt::new(m.text_str().replace('\n', " "), m.id.clone()).foot(locale::time(m.time.created))));
        self.open_dialog(Dialog::select("fork", Select::new("Fork session", opts), Size::Large));
    }

    pub fn fork(&mut self, sid: &str, before: Option<String>) {
        // The pending view (`DialogFork`): the "Fork session" header and a spinner at the list inset.
        let spin = if self.config.animations() { format!("{} Forking session…", crate::ui::text::SPINNER_GLYPH) } else { "⋯ Forking session…".to_string() };
        let muted = self.theme().text.muted;
        let mut td = TextDialog::new("Fork session", vec![crate::ui::text::SLine::new(vec![crate::ui::text::seg(spin, crate::ui::text::fg(muted))])]);
        td.inset = Some(crate::ui::dialog::DIALOG_LIST_INSET);
        let mut d = Dialog::text("fork-pending", td);
        d.size = Size::Large;
        self.dialogs.clear();
        self.open_dialog(d);
        let message = before.as_ref().and_then(|b| self.store.messages(sid).iter().find(|m| &m.id == b && m.kind == "user").cloned());
        let sid = sid.to_string();
        match message {
            // `restorePrompt(message, { allowMissing: false })`: a fork without its prompt is not what was asked for.
            Some(message) => self.restore_prompt(&message, false, move |app, r| match r {
                Ok(prompt) => app.fork_with(&sid, before, Some(prompt)),
                Err(e) => {
                    app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000));
                    app.dialogs.clear();
                }
            }),
            None => self.fork_with(&sid, before, None),
        }
    }

    fn fork_with(&mut self, sid: &str, before: Option<String>, prompt: Option<crate::state::PromptInfo>) {
        let c = self.client.clone();
        let s = sid.to_string();
        self.spawn(async move { c.session_fork(&s, before.as_deref()).await }, move |app, r| {
            let info = match r {
                Ok(info) => info,
                Err(e) => {
                    app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000));
                    app.dialogs.clear();
                    return;
                }
            };
            let id = info.id.clone();
            app.store.remember(info);
            app.navigate(Route::Session(id));
            if let Some(p) = prompt {
                app.history.reset();
                app.set_editor(&p);
            }
            app.dialogs.clear();
            app.toast(Toast::new("success", "Forked session").duration(4000));
        });
    }

    fn open_queued(&mut self) {
        let opts: Vec<Opt> = self.queued_prompts().iter().map(|i| Opt::new(i.payload.get("text").and_then(|t| t.as_str()).unwrap_or("").replace('\n', " "), i.id.clone())).collect();
        let mut s = Select::new("Queued prompts", opts);
        s.search_in_title = true;
        s.title_placeholder = Some("Search queued prompts".into());
        // `footerHints: [{ title: "steer", label: "enter", group: "primary" }]` (on the left in the legacy layout).
        s.hints = vec![("steer".into(), "enter".into())];
        s.hints_primary = true;
        s.actions = vec![
            Action::new("queued_prompt.undo", "undo"),
            Action::new("queued_prompt.delete", "delete"),
        ];
        self.open_dialog(Dialog::select("queued", s, Size::Medium));
    }

    fn open_stash(&mut self) {
        let opts = self.stash_options();
        let mut s = Select::new("Stash", opts);
        s.actions = vec![Action::new("stash.delete", "delete")];
        self.open_dialog(Dialog::select("stash", s, Size::Medium));
    }

    /// The open stash list follows the shared file (`stash.list()`): the selection stays on its entry when it is
    /// still listed, and a delete waiting for its confirmation is dropped.
    pub fn refresh_stash_dialog(&mut self) {
        let opts = self.stash_options();
        let Some(d) = self.dialogs.last_mut().filter(|d| d.purpose == "stash") else { return };
        d.data = Value::Null;
        let Some(sel) = d.sel() else { return };
        let selected = sel.selected_value();
        sel.options = opts;
        match selected.and_then(|v| sel.visible().iter().position(|i| sel.options[*i].value == v)) {
            Some(i) => sel.selected = i,
            None => sel.selected = sel.selected.min(sel.visible().len().saturating_sub(1)),
        }
        self.dirty = true;
    }

    fn stash_options(&self) -> Vec<Opt> {
        let now = locale::now_ms();
        self.stash
            .entries
            .iter()
            .rev()
            .map(|e| {
                let first = e.prompt.text.lines().next().unwrap_or("").trim().to_string();
                let diff = (now - e.timestamp) / 1000;
                let when = if diff < 60 {
                    "just now".to_string()
                } else if diff < 3600 {
                    format!("{}m ago", diff / 60)
                } else if diff < 86400 {
                    format!("{}h ago", diff / 3600)
                } else if diff < 86400 * 7 {
                    format!("{}d ago", diff / 86400)
                } else {
                    locale::datetime(e.timestamp)
                };
                let lines = e.prompt.text.lines().count();
                // The option names its entry, not its place: another terminal may change the list meanwhile.
                let mut o = Opt::new(locale::truncate(&first, 50), serde_json::to_string(e).unwrap_or_default()).desc(when);
                if lines > 1 {
                    o.footer = Some(format!("~{lines} lines"));
                }
                o
            })
            .collect()
    }

    fn open_mcp_dialog(&mut self) {
        self.open_mcp_dialog_at(None);
    }

    /// `DialogMcp`, with `initialServer` focused (`focusTarget`).
    pub(crate) fn open_mcp_dialog_at(&mut self, focus: Option<&str>) {
        let mut servers = self.loc().and_then(|l| l.mcp.clone()).unwrap_or_default();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        let t = self.theme().clone();
        let opts: Vec<Opt> = servers
            .iter()
            .map(|s| {
                let (footer, color) = match s.status.status.as_str() {
                    "pending" | "loading" => ("Connecting …", t.text.muted),
                    "connected" => ("Connected ✓", t.text.feedback.success.base),
                    "failed" => ("Failed !", t.text.feedback.error.base),
                    "needs_auth" => ("Sign in required →", t.text.feedback.warning.base),
                    _ => ("Disabled ○", t.text.muted),
                };
                let mut o = Opt::new(s.name.clone(), s.name.clone()).foot(footer);
                o.footer_color = Some(color);
                o
            })
            .collect();
        let mut sel = Select::new("MCP servers", opts);
        sel.search_in_title = true;
        sel.title_placeholder = Some("Search MCP servers".into());
        sel.actions = vec![Action::new("dialog.mcp.toggle", "toggle")];
        if let Some(name) = focus
            && let Some(i) = sel.visible().iter().position(|i| sel.options[*i].value == name)
        {
            sel.selected = i;
            sel.center = true;
        }
        self.open_dialog(Dialog::select("mcp", sel, Size::Medium));
    }

    fn open_status(&mut self) {
        let t = self.theme().clone();
        let servers = self.loc().and_then(|l| l.mcp.clone()).unwrap_or_default();
        let mut lines = Vec::new();
        use crate::ui::text::{SLine, Seg, bold, fg, seg};
        if servers.is_empty() {
            lines.push(SLine::new(vec![seg("No MCP servers", fg(t.text.base))]));
        } else {
            lines.push(SLine::new(vec![seg(format!("{} MCP server{}", servers.len(), if servers.len() == 1 { "" } else { "s" }), fg(t.text.base))]));
            for s in &servers {
                let (c, text) = match s.status.status.as_str() {
                    "connected" => (t.text.feedback.success.base, "Connected".to_string()),
                    "failed" => (t.text.feedback.error.base, s.status.error.clone().unwrap_or_default()),
                    "disabled" => (t.text.muted, "Disabled in configuration".to_string()),
                    "needs_auth" => (t.text.feedback.warning.base, format!("Needs authentication: {}", s.status.error.clone().unwrap_or_default())),
                    other => (t.text.muted, other.to_string()),
                };
                lines.push(SLine::new(vec![seg("• ", fg(c)), Seg::new(s.name.clone(), bold(fg(t.text.base))), seg(format!(" {text}"), fg(t.text.muted))]));
            }
        }
        self.open_dialog(Dialog::text("text", TextDialog::new("Status", lines)));
    }

    /// `DialogDebug` rows: (label, value).
    pub fn debug_entries(&self) -> Vec<(&'static str, String)> {
        let model = self.current_model().map(|m| format!("{}/{}", m.provider_id, m.id));
        vec![
            ("Version", format!("{} ({})", self.opts.version, self.opts.channel)),
            ("Date", locale::iso(locale::now_ms())),
            ("OS", crate::util::system::describe_os()),
            ("Terminal", crate::util::system::describe_terminal()),
            ("Session ID", self.session_id().map(|s| s.to_string()).unwrap_or_else(|| "n/a".into())),
            ("Model", model.unwrap_or_else(|| "n/a".into())),
        ]
    }

    pub fn open_debug(&mut self) {
        let entries = self.debug_entries();
        let text: String = entries.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n");
        let mut d = Dialog::text("debug", debug_dialog(self, &entries, false));
        d.size = Size::Large;
        d.data = json!({ "text": text, "entries": entries.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>() });
        self.open_dialog(d);
    }
}

/// `DialogExportResult`: the saved path (`Saved to …`, underlined, and `copy path c` under the new designs; the path
/// and a `Close` button in the legacy layout).
pub fn export_result(app: &App, path: &str, copied: bool) -> TextDialog {
    use crate::ui::text::{SLine, fg, seg};
    let t = app.theme().dialog().clone();
    if !app.new_designs() {
        let mut td = TextDialog::new("Session exported", vec![SLine::new(vec![seg(path.to_string(), fg(t.text.base))])]);
        td.button = Some("Close".into());
        return td;
    }
    let w = (Size::Medium.width() as usize).min(app.size.0.saturating_sub(2) as usize).saturating_sub(DIALOG_INSET * 2);
    let underline = fg(t.text.muted).add_modifier(ratatui::style::Modifier::UNDERLINED);
    let lines = crate::ui::text::wrap_word_ot(&[seg("Saved to ", fg(t.text.base)), seg(path.to_string(), underline)], w.max(1)).into_iter().map(SLine::new).collect();
    let copy = if copied { FooterItem::new("copied", "✓").color(t.text.feedback.success.base) } else { FooterItem::new("copy path", "c") };
    TextDialog::new("Session exported", lines).footer(Footer { primary: vec![copy], ..Default::default() })
}

/// `DialogDebug`: label column (10 + gap), word-wrapped values, the note and `copy enter` footer; under the new
/// designs the note is the header's description and `c` copies.
pub fn debug_dialog(app: &App, entries: &[(&str, String)], copied: bool) -> TextDialog {
    use crate::ui::text::{SLine, Wrap, fg, seg, wrap};
    let t = app.theme().dialog().clone();
    let w = (Size::Large.width() as usize).min(app.size.0.saturating_sub(2) as usize).saturating_sub(DIALOG_INSET * 2);
    let mut lines = Vec::new();
    for (k, v) in entries {
        let rows = wrap(&[seg(v.clone(), fg(t.text.base))], w.saturating_sub(11).max(1), Wrap::Word);
        for (i, r) in rows.into_iter().enumerate() {
            let label = if i == 0 { format!("{k:<10} ") } else { " ".repeat(11) };
            lines.push(SLine::new(r).prefixed(&[seg(label, fg(t.text.muted))]));
        }
    }
    let nd = app.new_designs();
    let key = if nd { "c" } else { "enter" };
    let copy = if copied { FooterItem::new("✓ copied", key).color(t.text.feedback.success.base) } else { FooterItem::new("copy", key) };
    if nd {
        let mut td = TextDialog::new("Debug", lines).footer(Footer { primary: vec![copy], ..Default::default() });
        td.description = Some("Share this when reporting an issue".into());
        return td;
    }
    TextDialog::new("Debug", lines).footer(Footer { children: vec![seg("Share this when reporting an issue.", fg(t.text.muted))], secondary: vec![], primary: vec![copy] })
}

/// The `/btw` answer (`Answer` in `feature-plugins/prompt/btw.tsx`).
pub fn btw_answer(app: &App, question: &str, answer: &str, copied: bool) -> Dialog {
    let base = app.theme().clone();
    let t = base.dialog().clone();
    let width = (Size::Large.width() as usize).min(app.size.0.saturating_sub(2) as usize).saturating_sub(DIALOG_INSET * 2).max(1);
    let st = crate::theme::SyntaxStyle::from_theme(&base);
    let label = |id: &str| app.session_link_label(id);
    let links = crate::ui::markdown::SessionLinks::new(&label);
    let o = crate::ui::markdown::MdOpts { theme: &base, syntax: &st, conceal: true, fg: base.markdown.text, streaming: false, links: Some(&links), blocks: crate::ui::markdown::Blocks::fences(app.builtin_active("opencode.latex"), app.builtin_active("opencode.merman")).on_screen(app.size.0 as usize) };
    let lines = crate::ui::markdown::render(answer, width, &o);
    let links = links.take();
    let question_line = question.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut td = TextDialog::new("/btw", lines);
    td.title_extra = Some((question_line, true));
    td.header_gap = 2;
    td.band = Some(base.background.raised.high);
    // The scrollbox holds at most max(8, 60% of the terminal) rows, including its padding rows.
    let max = ((app.size.1 as f64 * 0.6).floor() as usize).max(8).saturating_sub(2);
    td.height = Some(max).filter(|m| td.lines.len() > *m);
    td.footer = Some(if app.new_designs() {
        let copy = if copied { FooterItem::new("✓ copied", "").color(t.text.feedback.success.base) } else { FooterItem::new("copy response", "c") };
        Footer { primary: vec![copy], ..Default::default() }
    } else {
        let copy = if copied { FooterItem::new("✓ copied", "").color(t.text.feedback.success.base) } else { FooterItem::new("copy", "c") };
        Footer { secondary: vec![copy, FooterItem::new("scroll", "j/k ↑/↓")], ..Default::default() }
    });
    let mut d = Dialog::text("btw-answer", td);
    d.size = Size::Large;
    d.centered = true;
    // The labels its session links showed, so a change renders the answer again.
    d.data = json!({ "question": question, "answer": answer, "copied": copied, "links": links });
    d
}

/// `/copy`: the text of the latest assistant message or completed compaction with a summary
/// (whichever is later) before the revert point. `None` when there is none; empty text when the
/// assistant message has no text parts.
pub fn last_assistant_text(messages: &[Message], revert: Option<&str>) -> Option<String> {
    // `messagesBeforeRevert`: the messages before the boundary's place, all of them when it isn't loaded.
    let end = revert.and_then(|b| messages.iter().position(|m| m.id == b)).unwrap_or(messages.len());
    let m = messages[..end]
        .iter()
        .rev()
        .find(|m| m.kind == "assistant" || (m.kind == "compaction" && m.status.as_deref() == Some("completed") && m.summary.as_deref().is_some_and(|s| !s.trim().is_empty())))?;
    if m.kind == "compaction" {
        return Some(m.summary.as_deref().unwrap_or("").trim().to_string());
    }
    Some(
        m.content
            .iter()
            .filter_map(|c| if let Content::Text { text, .. } = c { Some(text.as_str()) } else { None })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
    )
}

/// `path.join(cwd, "session-" + crypto.randomUUID() + ".<ext>")`.
pub(crate) fn export_path(cwd: &std::path::Path, ext: &str) -> std::path::PathBuf {
    cwd.join(format!("session-{}.{ext}", random_uuid()))
}

/// `crypto.randomUUID()`: a lowercase, hyphenated version 4 UUID.
pub(crate) fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
thread_local! {
    /// Tests never start a browser; the URLs `open_url` was given are recorded here.
    pub static TEST_OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn open_url(url: &str) {
    #[cfg(test)]
    {
        TEST_OPENED.with(|o| o.borrow_mut().push(url.to_string()));
        return;
    }
    #[cfg_attr(test, allow(unreachable_code))]
    let cmd =if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
    let _ = std::process::Command::new(cmd).arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}
