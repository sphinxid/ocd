//! Application state, event loop and data synchronization (`src/app.tsx`).

pub mod busy;
pub mod client_mcp;
pub mod commands;
pub mod compaction_fold;
pub mod config_watch;
pub mod composer;
pub mod diffview;
pub mod escape;
pub mod go_upsell;
pub mod goal;
pub mod event_loop;
pub mod stats;
pub mod input;
pub mod migration;
pub mod execute;
pub mod find;
pub mod highlights;
pub mod images;
pub mod integration;
pub mod location;
pub mod media;
pub mod session_list;
pub mod sidebar_todo;
pub mod panel;
pub mod plugins;
pub mod program_status;
pub mod restore;
pub mod tab_fx;
pub mod selection;
pub mod tabs;
pub mod tcache;
pub mod terminal;
pub mod update;
pub mod usage;
pub mod view;
pub mod workspace;

use crate::api::sse::{ConnStatus, SseMsg};
use crate::api::types::*;
use crate::api::{Client, error_message};
use crate::config::Config;
use crate::keymap::{Keybinds, Stroke};
use crate::state::{History, KeyedStore, ModelPrefs, SessionPins, Stash};
use crate::store::{Catalog, Effect, Store};
use crate::theme::{Mode, Rgba, SyntaxStyle, ThemeManager};
use crate::ui::dialog::Dialog;
use crate::ui::prompt::Editor;
use crate::ui::text::Click;
use crate::util::locale::now_ms;
use ratatui::layout::Rect;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// Options for [`crate::run`].
#[derive(Clone, Debug, Default)]
pub struct TuiOptions {
    /// Server base URL, e.g. `http://127.0.0.1:4096`.
    pub url: String,
    /// Basic-auth password (username `opencode`).
    pub password: Option<String>,
    /// Launch directory (default location).
    pub directory: String,
    /// `--session <id>` of a session that exists.
    pub session: Option<String>,
    /// `--session <id>` of a session that doesn't exist yet: the first session created from Home takes this ID
    /// (`newSessionID`).
    pub new_session_id: Option<String>,
    /// `--continue`.
    pub continue_last: bool,
    /// `--fork` (with `--session`/`--continue`).
    pub fork: bool,
    /// `--prompt <text>`.
    pub prompt: Option<String>,
    /// `--model provider/model`.
    pub model: Option<String>,
    /// `--agent <id>`.
    pub agent: Option<String>,
    /// `--auto`: start with permissions auto-accepted.
    pub auto: bool,
    /// Storage channel segment for `<state>/<channel>/tui`.
    pub channel: String,
    /// App version shown in the home footer.
    pub version: String,
    /// Terminal environment variables forwarded to new sessions.
    pub environment: HashMap<String, String>,
    /// Managed background service controls (`server.service`); `None` for `--server` and
    /// `--standalone`.
    pub service: Option<ServiceHooks>,
    /// The CLI's update checks (`TuiInput.updater`); `None` hides `/update` and the update notice.
    pub updater: Option<update::UpdaterHooks>,
    /// `server.storageKey` (2.6.4, #70890): set for an explicit `--server` other than the registered service, so its
    /// tabs and terminal selections are saved apart from every other server's (`tabs-<key>.json`).
    pub storage_key: Option<String>,
    /// `server.local`: the server runs on this machine, so it can read file paths from this terminal
    /// (pasted attachments send their source path). False for `--server`.
    pub local_server: bool,
}

impl TuiOptions {
    /// `shouldContinue`: an explicit `--session`, existing or new, takes precedence over `--continue`.
    pub fn should_continue(&self) -> bool {
        self.continue_last && self.session.is_none() && self.new_session_id.is_none()
    }

    /// Only `--fork` with `--session`, or `--continue` without an explicit `--session`, waits on the server before
    /// mounting.
    pub fn resolves_session(&self) -> bool {
        if self.session.is_some() { self.fork } else { self.should_continue() }
    }
}

/// An async endpoint resolution (`Service.ensure` behind a managed-service control).
pub type EndpointHook = std::sync::Arc<dyn Fn() -> futures::future::BoxFuture<'static, anyhow::Result<crate::api::Endpoint>> + Send + Sync>;

/// `TuiInput.server.service`: how the TUI recovers its managed background service.
#[derive(Clone)]
pub struct ServiceHooks {
    /// `service.reconnect()`: find the running service, starting it again if it stopped
    /// (possibly on a new port/password).
    pub reconnect: EndpointHook,
    /// `service.restart()`: stop the service (handing persistent terminals off) and start it again.
    pub restart: EndpointHook,
}

impl std::fmt::Debug for ServiceHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServiceHooks")
    }
}

pub type Apply = Box<dyn FnOnce(&mut App) + Send>;

pub enum AppMsg {
    Sse(SseMsg),
    Apply(Apply),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    Home,
    Session(String),
    /// Plugin route (`diff`, `stats`).
    Plugin(String),
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub title: Option<String>,
    pub message: String,
    pub variant: String,
    pub duration: u64,
    pub action: Option<(String, String)>,
    pub shown: Option<Instant>,
}

impl Toast {
    pub fn new(variant: &str, message: impl Into<String>) -> Toast {
        Toast { title: None, message: message.into(), variant: variant.into(), duration: 5000, action: None, shown: None }
    }
    pub fn title(mut self, t: impl Into<String>) -> Toast {
        self.title = Some(t.into());
        self
    }
    pub fn duration(mut self, d: u64) -> Toast {
        self.duration = d;
        self
    }
}

/// Per-session view state.
#[derive(Clone, Debug, Default)]
pub struct SessionView {
    /// Lines scrolled up from the bottom (0 = following).
    pub scroll_from_bottom: usize,
    pub expanded: HashMap<String, bool>,
    pub sidebar_open: Option<bool>,
    pub loaded: bool,
    /// Invisible lines appended so a jump target can reach the viewport top.
    pub nav_slack: usize,
    /// A Find or message jump placed the view (`navigationMessage`): the reader counts as away from the latest, so
    /// "Jump to latest" shows even when the target sits at the very bottom, until a scroll or a jump to the bottom.
    pub nav_message: bool,
    /// The `compaction_fold` experiment: the compactions folded as last drawn, where the viewport's top line was
    /// then, and a fold the reader asked for (message ID, open) not drawn yet.
    pub folded: Option<Vec<String>>,
    pub fold_anchor: Option<(crate::ui::transcript::Row, usize)>,
    pub fold_toggle: Option<(String, bool)>,
}

/// Autocomplete popup state.
#[derive(Clone, Debug, Default)]
pub struct Autocomplete {
    pub mode: String,
    pub index: usize,
    pub selected: usize,
    pub items: Vec<AcItem>,
    pub loading: bool,
    pub error: bool,
    pub query: String,
    pub armed: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct AcItem {
    pub display: String,
    pub description: Option<String>,
    pub label: Option<String>,
    pub value: String,
    pub kind: String,
    pub directory: bool,
    pub data: Value,
    /// A file option's path without its line range (`part.path`, what frecency records).
    pub path: Option<String>,
    pub destructive: Option<String>,
}

/// What OpenTUI sends when the renderer stops: the terminal's default cursor color and style.
pub const CURSOR_RESET: &str = "\x1b]12;default\x07\x1b]112\x07\x1b[0 q";

/// The cursor color (OSC 12) and style (DECSCUSR) the terminal was last given. Like OpenTUI's renderer, each is
/// sent only when it changes, while a text input shows the cursor; nothing is sent while none does.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CursorSent {
    pub style: Option<u8>,
    pub color: Option<crate::theme::Rgba>,
}

impl CursorSent {
    /// The escape sequences that bring the terminal to `look`.
    pub fn update(&mut self, look: Option<(u8, crate::theme::Rgba)>) -> String {
        let Some((style, color)) = look else { return String::new() };
        let mut out = String::new();
        if self.color != Some(color) {
            out.push_str(&format!("\x1b]12;#{:02x}{:02x}{:02x}\x07", color.r, color.g, color.b));
            self.color = Some(color);
        }
        if self.style != Some(style) {
            out.push_str(&format!("\x1b[{style} q"));
            self.style = Some(style);
        }
        out
    }
}

/// Permission prompt UI state.
#[derive(Clone, Debug, Default)]
pub struct PermissionUi {
    pub id: String,
    pub selected: usize,
    pub expanded: bool,
    pub rejecting: bool,
    pub reject_text: String,
}

/// Form prompt UI state.
#[derive(Clone, Debug, Default)]
pub struct FormUi {
    pub id: String,
    pub tab: usize,
    pub row: usize,
    pub answers: serde_json::Map<String, Value>,
    pub editing: bool,
    pub text: String,
    pub error: Option<String>,
    pub acknowledged: HashSet<String>,
    pub review_scroll: usize,
}

pub struct App {
    pub opts: TuiOptions,
    pub client: Client,
    pub store: Store,
    pub config: Config,
    pub keybinds: Keybinds,
    pub themes: ThemeManager,
    pub syntax: SyntaxStyle,
    pub thinking_syntax: SyntaxStyle,
    pub route: Route,
    pub editor: Editor,
    pub dialogs: Vec<Dialog>,
    pub toast: Option<Toast>,
    pub toast_queue: Vec<Toast>,
    pub views: HashMap<String, SessionView>,
    pub connection: ConnStatus,
    pub connection_since: Instant,
    pub ever_connected: bool,
    pub pending_keys: Vec<Stroke>,
    pub pending_deadline: Option<Instant>,
    pub hits: Vec<(Rect, Click)>,
    pub dialog_hits: Vec<(Rect, crate::ui::dialog::DialogHit)>,
    pub size: (u16, u16),
    pub tx: UnboundedSender<AppMsg>,
    pub quit: bool,
    pub start: Instant,
    pub history: History,
    pub stash: Stash,
    pub models: ModelPrefs,
    pub pins: SessionPins,
    pub keyed: KeyedStore,
    pub agent_current: Option<String>,
    pub agent_drafts: HashMap<String, String>,
    pub model_selection: HashMap<String, ModelRef>,
    pub autoaccept: bool,
    pub autocomplete: Option<Autocomplete>,
    pub dismissed_text: Option<String>,
    pub interrupt: u8,
    pub interrupt_at: Option<Instant>,
    /// The permission request last shown (`promptedPermission`): it stays until answered, so a newer request can't
    /// take its place under the cursor (2.4.3).
    pub shown_permission: std::cell::RefCell<Option<String>>,
    /// Transcript wheel scrolling: acceleration and the fractional remainder.
    pub wheel: input::Wheel,
    pub placeholder: usize,
    pub permission_ui: Option<PermissionUi>,
    pub form_ui: Option<FormUi>,
    pub tabs: Vec<String>,
    pub closed_tabs: Vec<String>,
    pub shell_output: HashMap<String, String>,
    pub drafts: HashMap<String, crate::state::PromptInfo>,
    /// Prompts an undo or revert appended to a session's composer or draft, oldest first, with the byte offset they
    /// went to, so a redo can take them back (`draft-stash.ts` `restored`, 2.4.5 #68098).
    pub restored_prompts: HashMap<String, Vec<(crate::state::PromptInfo, usize)>>,
    /// The cursor the last frame showed: its DECSCUSR style and color (`None`: no text input owns it).
    pub cursor_look: Option<(u8, crate::theme::Rgba)>,
    /// Tab motion (`session-tabs.tsx`): per-tab pulses and tweens of the rail and the strip, and the last step.
    pub rail_fx: HashMap<String, tab_fx::RailFx>,
    pub strip_fx: HashMap<String, tab_fx::StripFx>,
    pub rail_shimmer: HashMap<String, tab_fx::TitleShimmer>,
    pub strip_shimmer: HashMap<String, tab_fx::TitleShimmer>,
    pub fx_last: Option<Instant>,
    /// `promptPulses`: prompts enqueued into a tabbed session that was not routed, per root session.
    pub prompt_pulses: HashMap<String, u64>,
    /// The session-tabs context's `focused` (focus events and any key) and the viewed-state acknowledgements
    /// (`session.view`): the idle watermark acknowledged per root session, and the retry timer and attempt.
    pub view_focus: Option<bool>,
    pub view_acked: HashMap<String, i64>,
    pub view_retry: (Option<Instant>, u32),
    /// Sessions whose title is being generated (`data.session.title.pending`).
    pub title_generating: std::collections::HashSet<String>,
    /// `runPendingAction`: inbox items with an undo in flight.
    pub pending_actions: std::collections::HashSet<String>,
    /// Bytes of `media:` refs read so far (`createMediaCache`).
    pub media: std::sync::Arc<media::MediaCache>,
    /// Terminal images: capabilities, this frame's placements and what the terminal shows.
    pub gfx: crate::graphics::Graphics,
    /// Decoded images by source URI.
    pub images: crate::graphics::store::Store,
    /// The image boxes of this frame: their strip's images and the box's index (`image.preview:<n>` clicks).
    pub image_hits: Vec<(Vec<String>, Vec<Option<String>>, usize)>,
    /// Where the last frame put the terminal cursor (`None`: hidden).
    pub frame_cursor: Option<(u16, u16)>,
    pub epilogue: Option<String>,
    pub default_model: Option<ModelRef>,
    pub prompt_sent: bool,
    /// `--prompt` waiting for the session that `--continue` or `--session --fork` opens (`args.takePrompt`).
    pub startup_prompt: Option<String>,
    /// `--continue` or `--session --fork` is still looking up the session to open: nothing mounts until it settles
    /// (2.6.4, #71300), and "Loading session…" shows after half a second.
    pub resolving: bool,
    /// Pinned sessions fetched by ID on this connection (`sync_pins`).
    pub pins_requested: HashSet<String>,
    /// When the startup loading notice appeared (`StartupLoading`): it stays up at least three seconds.
    pub startup_loading_shown: Option<Instant>,
    /// `--prompt` to submit once its view is ready: the session it filled (`None`: Home) and the text.
    pub startup_submit: Option<(Option<String>, String)>,
    pub theme_preview_initial: Option<String>,
    pub notified: HashSet<String>,
    pub focused: Option<bool>,
    /// The folded compaction line under the mouse (`compaction_fold`).
    pub compaction_hover: Option<String>,
    pub prompt_rect: Rect,
    pub transcript_rect: Rect,
    pub transcript_lines: usize,
    pub frame: u64,
    pub dirty: bool,
    /// Another frame wanted by something laid out during a draw (`dirty` is cleared after each draw).
    pub redraw: bool,
    pub suspend_requested: bool,
    pub editor_requested: bool,
    pub dialog_rect: Option<Rect>,
    pub render_rev: u64,
    pub update: update::UpdateUi,
    pub tab_menu: Option<tabs::TabMenu>,
    pub rail_pref: u16,
    pub rail_scroll: u16,
    pub resizing: Option<tabs::Resizing>,
    pub last_handle_click: Option<Instant>,
    pub tab_hits: Vec<(Rect, Option<String>)>,
    pub previous_route: Option<Route>,
    pub diff: Option<diffview::DiffViewer>,
    /// The session side panel (`/diff` inside a session) and its requested presentation.
    pub panel: Option<panel::PanelTarget>,
    pub panel_requested: panel::Presentation,
    pub diff_memory: Option<String>,
    pub stats: Option<stats::StatsState>,
    pub terminal_lists: HashMap<String, Vec<Value>>,
    pub terminal_states: HashMap<String, terminal::TermState>,
    pub terminal_open: bool,
    pub terminals_available: bool,
    /// Whether the latest terminal support check finished (`terminals.checked()`): false until the first connection
    /// and while a reconnect's check runs.
    pub terminal_check: tokio::sync::watch::Sender<bool>,
    /// Input for terminals whose pane has not attached yet (TUI tools).
    pub terminal_pending: HashMap<String, Vec<Vec<u8>>>,
    /// The TUI tools' connection and the key it was opened for (`client-mcp` experiment).
    pub client_mcp: Option<(String, client_mcp::Connection)>,
    pub right_focus: bool,
    pub pane_pref: Option<u16>,
    pub terminal_rect: Rect,
    pub composer: Option<composer::Composer>,
    pub subagents_active: bool,
    /// Find in session's bar, while open (`session-find` experiment).
    pub find: Option<find::FindState>,
    /// Incremental transcript render cache (see `tcache`).
    pub tcache: tcache::TranscriptCache,
    /// Sessions looked up because a message links them (each once).
    pub link_lookups: HashSet<String>,
    /// Bumped whenever the syntax styles are rebuilt (render caches key on it).
    pub style_epoch: u64,
    /// Palette replies that came after the startup probe and do not make a usable palette yet.
    late_palette: Option<crate::theme::TerminalColors>,
    /// Fixed clock for tests (`now()` returns it when set).
    pub clock: Option<i64>,
    /// Rendered file diffs of the diff viewer, by content/width/theme hash.
    #[allow(clippy::type_complexity)]
    pub diff_cache: std::cell::RefCell<HashMap<u64, (Vec<crate::ui::text::SLine>, Vec<usize>)>>,
    /// Native-style mouse text selection over the rendered screen.
    pub selection: Option<selection::Selection>,
    /// Last rendered frame (selection text source).
    pub last_frame: Option<ratatui::buffer::Buffer>,
    /// V1 history import badge: current progress and when the badge appeared (spinner phase).
    pub migration: Option<(migration::MigrationProgress, Instant)>,
    /// Busy turns per session (status line above the prompt; an ocd addition).
    pub busy: HashMap<String, busy::Turn>,
    /// Failed assistant messages whose free-limit notice was already handled.
    pub free_limits_handled: HashSet<String>,
    /// In-memory copy of the `go-upsell` storage: last time the offer opened, and "don't show again".
    pub go_upsell_memory: (Option<i64>, bool),
    /// The integration whose models the picker waits for right after a sign-in, and that wait's number (2.6.4).
    pub model_discovering: Option<(String, u64)>,
    /// OSC 7501 records last sent to the terminal.
    pub program_status: program_status::ProgramStatus,
    /// The open tabs this terminal has shown (`programSessions`'s previous value).
    pub program_visited: HashSet<String>,
    /// The location last synced and whether the server reported it missing.
    pub location: location::LocationState,
    /// The session list dialog's server search.
    pub session_search: session_list::SessionSearch,
    /// The Open dialog's own session list (`session.list` on open) and the session its filter names by exact ID.
    pub open_sessions: workspace::OpenSessions,
    /// The command palette's session lookup by ID (2.4.5, #67779).
    pub palette_session: workspace::PaletteSession,
    /// Project names by ID (`data.project`), from project listings.
    pub project_names: HashMap<String, String>,
    /// The plugin manager dialog's state.
    pub plugins: plugins::PluginsState,
    /// Built-in features disabled from `/plugins` for this run.
    pub disabled_builtins: HashSet<String>,
    /// Live reload of `cli.json`.
    pub config_watch: config_watch::ConfigWatch,
    /// The open `/connect` dialogs and their sign-in attempts.
    pub integration: integration::Flows,
    /// The routed session's `/goal` (goal plugin RPC).
    pub goal: goal::GoalTracker,
    /// Usage-limit warnings already shown (`<provider>/<model>:low|reached`): each shows once per
    /// process, however many sessions use the model (one `App` per process).
    pub usage_warned: HashSet<String>,
}

impl App {
    pub fn new(opts: TuiOptions, config: Config, tx: UnboundedSender<AppMsg>) -> App {
        let client = Client::new(&opts.url, opts.password.as_deref(), &opts.directory);
        let mode = match config.theme_mode() {
            "light" => Mode::Light,
            _ => Mode::Dark,
        };
        let lock = Mode::parse(config.theme_mode());
        let mut themes = ThemeManager::new(config.theme_name(), mode, lock);
        themes.set_new_designs(config.new_designs());
        let syntax = SyntaxStyle::from_theme(&themes.current);
        let thinking_syntax = SyntaxStyle::muted(&themes.current);
        let state = crate::util::paths::state_dir();
        let history = History { server: crate::state::prompt_server(&opts.url), ..History::load(state.join("prompt-history.jsonl")) };
        let stash = Stash { server: crate::state::prompt_server(&opts.url), ..Stash::load(state.join("prompt-stash.jsonl")) };
        // Once both are read (and rewritten), the kept images neither names are pruned (2.5.1). Unit tests leave the
        // state directory's files alone.
        if !cfg!(test) {
            crate::state::prompt_media::prune_prompt_media(&state);
        }
        let keybinds = config.keybinds();
        let channel = if opts.channel.is_empty() { "latest".to_string() } else { opts.channel.clone() };
        let autoaccept = opts.auto || config.permissions_mode() == "autoaccept";
        let route = match &opts.session {
            Some(id) if !opts.fork => Route::Session(id.clone()),
            _ => Route::Home,
        };
        let mut app = App {
            client,
            store: Store::new(&opts.directory),
            keybinds,
            themes,
            syntax,
            thinking_syntax,
            route,
            editor: Editor::new(),
            dialogs: Vec::new(),
            toast: None,
            toast_queue: Vec::new(),
            views: HashMap::new(),
            connection: ConnStatus::Connecting,
            connection_since: Instant::now(),
            ever_connected: false,
            pending_keys: Vec::new(),
            pending_deadline: None,
            hits: Vec::new(),
            dialog_hits: Vec::new(),
            size: (80, 24),
            tx,
            quit: false,
            start: Instant::now(),
            history,
            stash,
            models: ModelPrefs::load(state.join("model.json")),
            pins: SessionPins::load(state.join("session.json")),
            keyed: KeyedStore::new(&state, &channel),
            agent_current: opts.agent.clone(),
            agent_drafts: HashMap::new(),
            model_selection: HashMap::new(),
            autoaccept,
            autocomplete: None,
            dismissed_text: None,
            interrupt: 0,
            interrupt_at: None,
            shown_permission: Default::default(),
            wheel: Default::default(),
            placeholder: rand::random_range(0..3),
            permission_ui: None,
            form_ui: None,
            tabs: Vec::new(),
            closed_tabs: Vec::new(),
            shell_output: HashMap::new(),
            drafts: HashMap::new(),
            restored_prompts: HashMap::new(),
            pending_actions: Default::default(),
            media: Default::default(),
            gfx: crate::graphics::Graphics::new(crate::graphics::Caps::from_env(&|k| std::env::var(k).ok())),
            images: Default::default(),
            image_hits: Vec::new(),
            frame_cursor: None,
            cursor_look: None,
            rail_fx: HashMap::new(),
            strip_fx: HashMap::new(),
            rail_shimmer: HashMap::new(),
            strip_shimmer: HashMap::new(),
            fx_last: None,
            prompt_pulses: HashMap::new(),
            view_focus: None,
            title_generating: Default::default(),
            view_acked: HashMap::new(),
            view_retry: (None, 0),
            epilogue: None,
            default_model: None,
            prompt_sent: false,
            startup_prompt: None,
            resolving: opts.resolves_session(),
            pins_requested: HashSet::new(),
            startup_loading_shown: None,
            startup_submit: None,
            theme_preview_initial: None,
            notified: HashSet::new(),
            focused: None,
            compaction_hover: None,
            prompt_rect: Rect::default(),
            transcript_rect: Rect::default(),
            transcript_lines: 0,
            frame: 0,
            dirty: true,
            redraw: false,
            update: Default::default(),
            suspend_requested: false,
            editor_requested: false,
            dialog_rect: None,
            render_rev: 0,
            tab_menu: None,
            rail_pref: tabs::SESSION_SIDEBAR_WIDTH,
            rail_scroll: 0,
            resizing: None,
            last_handle_click: None,
            tab_hits: Vec::new(),
            previous_route: None,
            diff: None,
            panel: None,
            panel_requested: panel::Presentation::Panel,
            diff_memory: None,
            stats: None,
            terminal_lists: HashMap::new(),
            terminal_states: HashMap::new(),
            terminal_open: true,
            terminals_available: false,
            terminal_check: tokio::sync::watch::channel(false).0,
            terminal_pending: HashMap::new(),
            client_mcp: None,
            right_focus: false,
            pane_pref: None,
            terminal_rect: Rect::default(),
            composer: None,
            subagents_active: true,
            find: None,
            tcache: tcache::TranscriptCache::default(),
            link_lookups: HashSet::new(),
            style_epoch: 0,
            late_palette: None,
            clock: None,
            diff_cache: Default::default(),
            selection: None,
            last_frame: None,
            migration: None,
            busy: HashMap::new(),
            free_limits_handled: HashSet::new(),
            go_upsell_memory: (None, false),
            model_discovering: None,
            program_status: Default::default(),
            program_visited: HashSet::new(),
            location: Default::default(),
            session_search: Default::default(),
            open_sessions: Default::default(),
            palette_session: Default::default(),
            project_names: HashMap::new(),
            plugins: Default::default(),
            disabled_builtins: HashSet::new(),
            config_watch: Default::default(),
            integration: Default::default(),
            goal: Default::default(),
            usage_warned: HashSet::new(),
            config,
            opts,
        };
        // `--prompt` fills one composer (2.4.3): the session `--session` or `--continue` opens, or else the first Home
        // view. Either submits it once the view is ready; a later Home view neither refills nor submits it.
        if let Some(p) = app.opts.prompt.clone().filter(|p| !p.is_empty()) {
            let target = match &app.route {
                Route::Session(id) => Some(id.clone()),
                _ => None,
            };
            if target.is_none() && app.resolving {
                app.startup_prompt = Some(p);
            } else {
                app.editor.insert(&p);
                app.startup_submit = Some((target, p));
            }
        }
        app.load_tabs();
        let layout = app.keyed.get("layout");
        if let Some(w) = layout.as_ref().and_then(|v| v.get("verticalTabsWidth").and_then(|w| w.as_u64())) {
            app.rail_pref = w as u16;
        }
        app.pane_pref = layout.as_ref().and_then(|v| v.get("paneWidth").or_else(|| v.get("terminalWidth")).and_then(|w| w.as_u64())).map(|w| w as u16);
        app
    }

    /// Test/headless constructor.
    pub fn headless(opts: TuiOptions, config: Config) -> App {
        let (tx, _rx) = unbounded_channel();
        App::new(opts, config, tx)
    }

    // ---- async plumbing ----------------------------------------------------

    pub fn spawn<T: Send + 'static>(
        &self,
        fut: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
        then: impl FnOnce(&mut App, anyhow::Result<T>) + Send + 'static,
    ) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let tx = self.tx.clone();
        handle.spawn(async move {
            let r = fut.await;
            let _ = tx.send(AppMsg::Apply(Box::new(move |app| then(app, r))));
        });
    }

    /// Spawn a request whose errors become error toasts.
    pub fn call<T: Send + 'static>(
        &self,
        fut: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
        ok: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        self.spawn(fut, move |app, r| match r {
            Ok(v) => ok(app, v),
            Err(e) => app.toast_error(&e),
        });
    }

    pub fn toast(&mut self, t: Toast) {
        if self.toast.is_some() && !self.toast_queue.is_empty() {
            self.toast_queue.push(t);
            return;
        }
        let mut t = t;
        t.shown = Some(Instant::now());
        self.toast = Some(t);
        self.dirty = true;
    }

    pub fn toast_error(&mut self, e: &anyhow::Error) {
        self.toast(Toast::new("error", error_message(e)));
    }

    pub fn info(&mut self, msg: &str) {
        self.toast(Toast::new("info", msg));
    }

    // ---- derived state -----------------------------------------------------

    pub fn theme(&self) -> &crate::theme::Theme {
        &self.themes.current
    }

    pub fn session_id(&self) -> Option<&str> {
        match &self.route {
            Route::Session(id) => Some(id),
            _ => None,
        }
    }

    pub fn session(&self) -> Option<&SessionInfo> {
        self.session_id().and_then(|id| self.store.session(id))
    }

    /// Directory of the current location (session location or launch directory).
    pub fn location_dir(&self) -> String {
        self.session().map(|s| s.location.directory.clone()).filter(|d| !d.is_empty()).unwrap_or_else(|| self.opts.directory.clone())
    }

    pub fn loc(&self) -> Option<&crate::store::LocationData> {
        let d = self.location_dir();
        self.store.locations.get(&d).or_else(|| self.store.locations.get(&self.opts.directory))
    }

    pub fn all_agents(&self) -> Vec<AgentInfo> {
        self.loc().and_then(|l| l.agents.clone()).unwrap_or_default()
    }

    /// Selectable agents: `mode !== "subagent" && !hidden`.
    pub fn agents(&self) -> Vec<AgentInfo> {
        self.all_agents().into_iter().filter(|a| a.mode != "subagent" && !a.hidden).collect()
    }

    pub fn current_agent(&self) -> Option<AgentInfo> {
        let agents = self.agents();
        let selected = match self.session_id() {
            Some(sid) => self
                .agent_drafts
                .get(sid)
                .cloned()
                .or_else(|| self.opts.agent.clone())
                .or_else(|| self.store.session(sid).and_then(|s| s.agent.clone()))
                .or_else(|| self.agent_current.clone()),
            None => self.agent_current.clone(),
        };
        // A command can switch the session to a hidden agent, which stays out of the list but is still in use (2.4.3).
        let primary = self.all_agents().into_iter().filter(|a| a.mode != "subagent");
        primary.into_iter().find(|a| Some(&a.id) == selected.as_ref()).or_else(|| agents.first().cloned())
    }

    /// `useNewDesigns()` (`experimental["new-designs"] !== false`).
    pub fn new_designs(&self) -> bool {
        self.config.new_designs()
    }

    /// The categorical step agents take: the new designs keep their vivid accent at 400; 200 there is a muted tint.
    fn agent_step(&self) -> u32 {
        if self.new_designs() { 400 } else { 200 }
    }

    pub fn agent_colors(&self) -> HashMap<String, Rgba> {
        let t = self.theme();
        let step = self.agent_step();
        let mut colors: Vec<Rgba> = Vec::new();
        for i in 0..t.categorical.len() {
            let c = t.categorical(i, step);
            if !colors.iter().any(|x| x.same_value(&c)) {
                colors.push(c);
            }
        }
        if colors.is_empty() {
            colors.push(t.text.base);
        }
        let visible: Vec<AgentInfo> = self.all_agents().into_iter().filter(|a| !a.hidden).collect();
        visible
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let c = a.color.as_deref().and_then(Rgba::from_hex).unwrap_or(colors[i % colors.len()]);
                (a.id.clone(), c)
            })
            .collect()
    }

    pub fn default_agent_color(&self) -> Rgba {
        let t = self.theme();
        if t.categorical.is_empty() { t.text.base } else { t.categorical(0, self.agent_step()) }
    }

    pub fn agent_color(&self, id: &str) -> Rgba {
        self.agent_colors().get(id).copied().unwrap_or_else(|| self.default_agent_color())
    }

    pub fn model_list(&self) -> Vec<ModelInfo> {
        self.loc().and_then(|l| l.models.clone()).unwrap_or_default()
    }

    pub fn providers(&self) -> Vec<ProviderInfo> {
        self.loc().and_then(|l| l.providers.clone()).unwrap_or_default()
    }

    fn selection_key(&self) -> String {
        let agent = self.current_agent().map(|a| a.id).unwrap_or_default();
        match self.session_id() {
            Some(s) => format!("{s}:{agent}"),
            None => format!("{}:{agent}", self.location_dir()),
        }
    }

    pub fn model_valid(&self, m: &ModelRef) -> bool {
        let list = self.models_ref();
        list.is_empty() || list.iter().any(|x| x.provider_id == m.provider_id && x.id == m.id)
    }

    /// Current model: selection → CLI → session → agent → recent → server default.
    pub fn current_model(&self) -> Option<ModelRef> {
        if let Some(m) = self.model_selection.get(&self.selection_key()) {
            return Some(m.clone());
        }
        if let Some(cli) = &self.opts.model
            && let Some((p, m)) = cli.split_once('/')
        {
            return Some(ModelRef { provider_id: p.into(), id: m.into(), variant: None });
        }
        if let Some(m) = self.session().and_then(|s| s.model.clone()) {
            return Some(m);
        }
        if let Some(m) = self.current_agent().and_then(|a| a.model) {
            return Some(m);
        }
        let list = self.models_ref();
        for r in &self.models.recent {
            if list.iter().any(|x| x.provider_id == r.provider_id && x.id == r.model_id) {
                return Some(ModelRef { provider_id: r.provider_id.clone(), id: r.model_id.clone(), variant: None });
            }
        }
        self.default_model.clone()
    }

    pub fn current_variant(&self) -> Option<String> {
        let m = self.current_model()?;
        if let Some(v) = m.variant.clone().filter(|v| v != "default") {
            return Some(v);
        }
        self.models.variant(&format!("{}/{}", m.provider_id, m.id)).filter(|v| v != "default")
    }

    pub fn set_model(&mut self, m: ModelRef, recent: bool) {
        if recent {
            self.models.add_recent(&m.provider_id, &m.id);
        }
        let key = self.selection_key();
        self.model_selection.insert(key, m);
        self.dirty = true;
    }

    pub fn set_agent(&mut self, id: &str) {
        if !self.agents().iter().any(|a| a.id == id) {
            self.toast(Toast::new("warning", format!("Agent not found: {id}")).duration(3000));
            return;
        }
        let model = self.current_model();
        self.agent_current = Some(id.to_string());
        if let Some(sid) = self.session_id().map(|s| s.to_string()) {
            self.agent_drafts.insert(sid, id.to_string());
        }
        if let Some(m) = model
            && self.session_id().is_some()
        {
            let key = self.selection_key();
            self.model_selection.entry(key).or_insert(m);
        }
        self.dirty = true;
    }

    pub fn running(&self) -> bool {
        self.session_id().is_some_and(|s| self.store.is_running(s))
    }

    pub fn connected(&self) -> bool {
        self.connection == ConnStatus::Connected
    }

    pub fn view(&mut self, sid: &str) -> &mut SessionView {
        self.views.entry(sid.to_string()).or_default()
    }

    // ---- navigation --------------------------------------------------------

    pub fn navigate(&mut self, route: Route) {
        if self.route == route {
            return;
        }
        // Save draft of the current prompt.
        let key = self.session_id().unwrap_or("").to_string();
        if !self.editor.is_empty() {
            self.drafts.insert(key, self.editor.info());
        }
        self.editor = Editor::new();
        self.history.reset();
        self.autocomplete = None;
        // Find belongs to the session view it was opened in.
        self.find = None;
        self.permission_ui = None;
        self.form_ui = None;
        self.interrupt = 0;
        self.route = route;
        let key = self.session_id().unwrap_or("").to_string();
        if let Some(d) = self.drafts.remove(&key) {
            self.set_editor(&d);
        }
        self.placeholder = rand::random_range(0..3);
        self.right_focus = false;
        self.composer = None;
        // A panel belongs to its session: another route closes it.
        if self.panel.as_ref().is_some_and(|p| Some(p.session_id.as_str()) != self.session_id()) {
            self.close_panel();
        }
        if let Route::Session(id) = self.route.clone() {
            if self.terminals_available {
                self.refresh_terminals(&id);
            }
            self.open_tab(&id);
            self.sync_session(&id);
            self.epilogue_update();
        } else {
            self.epilogue = None;
        }
        self.dirty = true;
    }

    pub fn epilogue_update(&mut self) {
        if let Some(s) = self.session() {
            let title = crate::util::locale::truncate(&s.display_title(), 50);
            self.epilogue = Some(crate::ui::view_helpers::session_epilogue(&title, &s.id));
        }
    }

    // ---- tabs --------------------------------------------------------------

    fn tabs_key(&self) -> String {
        self.per_server_key("tabs")
    }

    /// `storage.store(key, { perServer: true })`: server-owned IDs are kept per explicit endpoint.
    pub fn per_server_key(&self, key: &str) -> String {
        match &self.opts.storage_key {
            Some(server) => format!("{key}-{server}"),
            None => key.to_string(),
        }
    }

    pub fn load_tabs(&mut self) {
        let v = self.keyed.get(&self.tabs_key()).unwrap_or(Value::Null);
        let state = if self.config.tabs_scope() == "global" { v.get("global").cloned() } else { v.get("cwd").and_then(|c| c.get(&self.opts.directory)).cloned() };
        self.tabs = state
            .and_then(|s| s.get("tabs").cloned())
            .and_then(|t| t.as_array().cloned())
            .map(|a| a.iter().filter_map(|t| t.get("sessionID").and_then(|s| s.as_str()).map(|s| s.to_string())).collect())
            .unwrap_or_default();
    }

    pub fn save_tabs(&self) {
        let tabs: Vec<Value> = self.tabs.iter().map(|id| serde_json::json!({ "sessionID": id })).collect();
        let global = self.config.tabs_scope() == "global";
        let dir = self.opts.directory.clone();
        self.keyed.update(&self.tabs_key(), move |v| {
            if !v.is_object() {
                *v = serde_json::json!({});
            }
            let state = serde_json::json!({ "tabs": tabs });
            if global {
                v["global"] = state;
            } else {
                if !v.get("cwd").is_some_and(|c| c.is_object()) {
                    v["cwd"] = serde_json::json!({});
                }
                v["cwd"][dir] = state;
            }
        });
    }

    /// The session the TUI starts on (`--session`) gets its tab at mount, like a session navigated to: upstream's
    /// tab effect follows the route from the start, not only its changes.
    pub fn open_initial_tab(&mut self) {
        if let Route::Session(id) = self.route.clone() {
            self.open_tab(&id);
        }
    }

    pub fn open_tab(&mut self, id: &str) {
        if !self.config.tabs_enabled() {
            return;
        }
        let root = self.store.root(id);
        if !self.tabs.contains(&root) {
            self.tabs.push(root);
            self.save_tabs();
        }
    }

    pub fn close_tab(&mut self, id: &str) {
        let Some(pos) = self.tabs.iter().position(|t| t == id) else { return };
        let removed = self.tabs.remove(pos);
        self.prompt_pulses.remove(&removed);
        self.closed_tabs.push(removed);
        self.save_tabs();
        let current_root = self.session_id().map(|s| self.store.root(s));
        if current_root.as_deref() == Some(id) {
            let next = self.tabs.get(pos).or_else(|| pos.checked_sub(1).and_then(|p| self.tabs.get(p))).cloned();
            match next {
                Some(n) => self.navigate(Route::Session(n)),
                None => self.navigate(Route::Home),
            }
        }
    }

    // ---- data sync ---------------------------------------------------------

    pub fn run_effects(&mut self, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::SessionSync(id) => self.fetch_session(&id),
                Effect::MessagesSync(id) => self.fetch_messages(&id),
                Effect::PendingSync(id) => self.fetch_pending(&id),
                Effect::ActiveSync => {
                    let c = self.client.clone();
                    self.spawn(async move { c.session_active().await }, |app, r| {
                        if let Ok(v) = r {
                            app.store.apply_active(&v);
                            // Sessions created before this connection (while disconnected, or before the client
                            // started) never delivered `session.created`; without their info a running child never
                            // joins its root's family.
                            let missing: Vec<String> =
                                app.store.active.iter().filter(|(id, running)| **running && app.store.session(id).is_none()).map(|(id, _)| id.clone()).collect();
                            for id in missing {
                                app.fetch_session(&id);
                            }
                            app.dirty = true;
                        }
                    });
                }
                Effect::LocationSync => self.sync_location(),
                Effect::JobSync(root) => self.list_jobs(root),
                Effect::Catalog(dir, cat) => self.fetch_catalog(&dir, cat),
                Effect::MessageGet(sid, mid) => {
                    let c = self.client.clone();
                    self.spawn(async move { c.message_get_refs(&sid, &mid).await.map(|v| (sid, v)) }, |app, r| {
                        if let Ok((sid, v)) = r
                            && let Some(m) = Message::from_value(v)
                        {
                            let list = app.store.messages.entry(sid).or_default();
                            match list.iter().position(|x| x.id == m.id) {
                                Some(i) => list[i] = m,
                                None => list.push(m),
                            }
                            app.dirty = true;
                        }
                    });
                }
            }
        }
    }

    /// `data.job.sync(rootID)`: the running jobs of a session tree (the session route syncs its root's tree once the
    /// session is loaded). A failed list is not retried until the next sync.
    pub fn sync_jobs(&mut self, root: &str) {
        if self.store.job_sync_start(root) {
            self.list_jobs(root.to_string());
        }
    }

    /// Request a tree's job list started by [`Store::job_sync_start`].
    fn list_jobs(&mut self, root: String) {
        let c = self.client.clone();
        let sid = root.clone();
        self.spawn(async move { c.job_list_running(&sid).await }, move |app, r| {
            let again = match r {
                Ok(list) => app.store.apply_job_list(&root, Some(list)),
                Err(e) => {
                    let again = app.store.apply_job_list(&root, None);
                    app.evict_missing(&e);
                    again
                }
            };
            if again {
                app.sync_jobs(&root);
            }
            app.dirty = true;
        });
    }

    /// `evictMissing`: a `SessionNotFound` answer marks the session deleted. `true` when it did.
    fn evict_missing(&mut self, e: &anyhow::Error) -> bool {
        let Some(id) = crate::api::session_not_found(e) else { return false };
        self.store.mark_deleted(&id);
        self.dirty = true;
        true
    }

    pub fn fetch_session(&mut self, id: &str) {
        let c = self.client.clone();
        let id = id.to_string();
        let started = self.store.deletion_epoch;
        // A move that arrives while this is in flight wins over its answer (2.6.7).
        let reading = self.store.session_read_begin();
        self.spawn(async move { c.session_get(&id).await }, move |app, r| {
            let moves = app.store.session_read_end(reading);
            let info = match r {
                Ok(info) => info,
                Err(e) => {
                    app.evict_missing(&e);
                    return;
                }
            };
            // A session deleted while this was in flight stays deleted.
            if !app.store.deleted_since(&info.id, started) {
                let id = info.id.clone();
                app.store.outbox.remove(&info.id);
                app.store.remember_read(info, &moves);
                if app.session_id().is_some() {
                    app.epilogue_update();
                }
                // The route's session is synced: its tree's jobs follow.
                if app.session_id() == Some(id.as_str()) {
                    let root = app.store.root(&id);
                    app.sync_jobs(&root);
                }
                app.dirty = true;
            }
        });
    }

    /// Read a session's transcript again (`message.invalidate` then `message.sync`). A read already in flight is
    /// followed by one more once it settles. Live events that arrive meanwhile are merged into the answer, and only
    /// the newest read publishes: one an eviction or a deletion retired is dropped (2.6.7, #74465).
    pub fn fetch_messages(&mut self, id: &str) {
        // (Without a runtime nothing is read, so no read is left in flight.)
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let Some(token) = self.store.message_read_begin(id) else { return };
        let c = self.client.clone();
        let sid = id.to_string();
        // A re-read keeps the loaded history (2.4.3): older pages bridge a short gap, and kept messages that were
        // still running are read again.
        let history = self.store.history_snapshot(id);
        self.spawn(async move { anyhow::Ok((crate::store::reread::read_newest(&c, &sid, 100, &history).await, sid)) }, move |app, out| {
            let Ok((r, sid)) = out else { return };
            if let Err(e) = &r {
                app.evict_missing(e);
            }
            if app.store.message_read_end(&sid, token, r.ok()) {
                app.fetch_messages(&sid);
            }
            app.dirty = true;
        });
    }

    pub fn fetch_older(&mut self, id: &str) {
        let Some(cursor) = self.store.take_older_cursor(id) else { return };
        let c = self.client.clone();
        let sid = id.to_string();
        let from = cursor.clone();
        let owner = sid.clone();
        self.spawn(async move { c.messages_refs(&sid, 100, Some(&cursor.cursor)).await.map(|p| (sid, p)) }, move |app, r| {
            match r {
                Ok((sid, page)) => {
                    let msgs: Vec<Message> = page.data.into_iter().filter_map(Message::from_value).collect();
                    // A page whose transcript a newer read replaced no longer adjoins it (`loadMore`).
                    app.store.prepend_page(&sid, &from, msgs, page.cursor.next);
                    app.refresh_timeline();
                    app.dirty = true;
                }
                // The page can be read again (an open timeline waits for it otherwise).
                Err(_) => app.store.restore_older_cursor(&owner, &from),
            }
        });
    }

    pub fn fetch_pending(&mut self, id: &str) {
        let c = self.client.clone();
        let sid = id.to_string();
        let started = self.store.deletion_epoch;
        self.spawn(async move { c.inbox_refs(&sid).await.map(|p| (sid, p)) }, move |app, r| {
            let r = r.inspect_err(|e| {
                app.evict_missing(e);
            });
            if let Ok((sid, items)) = r
                && !app.store.deleted_since(&sid, started)
            {
                app.store.apply_pending(&sid, items);
                app.dirty = true;
            }
        });
    }

    /// Load everything a session view needs.
    pub fn sync_session(&mut self, id: &str) {
        if !self.store.loaded.contains(&format!("session:{id}")) {
            self.fetch_session(id);
        } else {
            // The route's session is loaded: sync its tree's jobs (`data.job.sync(data.session.root(sessionID))`).
            let root = self.store.root(id);
            self.sync_jobs(&root);
        }
        if !self.store.loaded.contains(&format!("session.message:{id}")) {
            self.store.loaded.insert(format!("session.message:{id}"));
            self.fetch_messages(id);
        }
        if !self.store.loaded.contains(&format!("session.pending:{id}")) {
            self.store.loaded.insert(format!("session.pending:{id}"));
            self.fetch_pending(id);
        }
        // Children (family): every direct subagent, paged 200 at a time, so a root's family cost
        // counts all of them. Then permissions/forms.
        let started = self.store.deletion_epoch;
        let reading = self.store.session_read_begin();
        let c = self.client.clone();
        let sid = id.to_string();
        self.spawn(
            async move {
                let mut all = Vec::new();
                let mut page = c.session_list(&[("parentID", sid.clone()), ("order", "desc".into()), ("limit", "200".into())]).await?;
                loop {
                    let full = page.data.len() >= 200;
                    let next = page.cursor.next.clone();
                    all.extend(page.data);
                    match next.filter(|_| full) {
                        Some(cursor) => page = c.session_list(&[("cursor", cursor), ("limit", "200".into())]).await?,
                        None => break,
                    }
                }
                Ok(all)
            },
            move |app, r| {
                let moves = app.store.session_read_end(reading);
                if let Ok(list) = r {
                    for s in list {
                        if !app.store.deleted_since(&s.id, started) {
                            app.store.remember_read(s, &moves);
                        }
                    }
                    app.dirty = true;
                }
            },
        );
        // The session's pending permissions replace its list, so one answered elsewhere clears (2.6.7, #72910).
        let c = self.client.clone();
        let sid = id.to_string();
        self.spawn(async move { c.session_permissions(&sid).await.map(|p| (sid, p)) }, move |app, r| {
            let r = r.inspect_err(|e| {
                app.evict_missing(e);
            });
            if let Ok((sid, list)) = r
                && !app.store.deleted_since(&sid, started)
                && app.store.apply_permission_list(&sid, list)
            {
                app.dirty = true;
            }
        });
        // Its forms too, with the forms created, answered or cancelled while the list was in flight.
        let c = self.client.clone();
        let sid = id.to_string();
        let forms = self.store.form_read_begin(id);
        self.spawn(async move { anyhow::Ok((c.session_forms(&sid).await, sid)) }, move |app, out| {
            let Ok((r, sid)) = out else { return };
            if let Err(e) = &r {
                app.evict_missing(e);
            }
            if app.store.form_read_end(&sid, forms, r.ok()) {
                app.dirty = true;
            }
        });
    }

    pub fn sync_location(&mut self) {
        let dir = self.location_dir();
        self.sync_location_info(dir);
        let dir = self.location_dir();
        for cat in [Catalog::Agents, Catalog::Models, Catalog::Providers, Catalog::Commands, Catalog::Skills, Catalog::Mcp, Catalog::References, Catalog::Vcs, Catalog::Shells, Catalog::Integrations] {
            self.fetch_catalog(&dir, cat);
        }
        let c = self.client.clone();
        let d2 = dir.clone();
        self.spawn(async move { c.default_model(Some(&d2)).await }, |app, r| {
            if let Ok(Some(m)) = r {
                app.default_model = Some(ModelRef { provider_id: m.provider_id, id: m.id, variant: None });
                app.dirty = true;
            }
        });
        let c = self.client.clone();
        let d2 = dir.clone();
        self.spawn(async move { c.forms(Some(&d2)).await }, |app, r| {
            if let Ok(list) = r {
                for f in list {
                    let entry = app.store.forms.entry(f.session_id.clone()).or_default();
                    if !entry.iter().any(|(x, _)| x.id == f.id) {
                        entry.push((f, None));
                    }
                }
                app.dirty = true;
            }
        });
        let c = self.client.clone();
        self.spawn(async move { c.permissions(Some(&dir)).await }, |app, r| {
            if let Ok(list) = r {
                for p in list {
                    let entry = app.store.permissions.entry(p.session_id.clone()).or_default();
                    if !entry.iter().any(|x| x.id == p.id) {
                        entry.push(p);
                    }
                }
                app.dirty = true;
            }
        });
    }

    pub fn fetch_catalog(&mut self, dir: &str, cat: Catalog) {
        self.store.mark_requested(dir, cat);
        let c = self.client.clone();
        let d = dir.to_string();
        macro_rules! fetch {
            ($call:ident, $field:ident) => {{
                let d2 = d.clone();
                self.spawn(async move { c.$call(Some(&d2)).await }, move |app, r| {
                    if let Ok(v) = r {
                        app.store.location_mut(&d).$field = Some(v);
                        app.dirty = true;
                    }
                });
            }};
        }
        match cat {
            Catalog::Agents => fetch!(agents, agents),
            Catalog::Models | Catalog::Providers => {
                // An open model picker lists what arrives, such as the models a sign-in's provider discovered (2.6.4).
                let d2 = d.clone();
                let models = matches!(cat, Catalog::Models);
                self.spawn(
                    async move { if models { c.models(Some(&d2)).await.map(|v| (Some(v), None)) } else { c.providers(Some(&d2)).await.map(|v| (None, Some(v))) } },
                    move |app, r| {
                        if let Ok((m, p)) = r {
                            let loc = app.store.location_mut(&d);
                            if let Some(m) = m {
                                loc.models = Some(m);
                            }
                            if let Some(p) = p {
                                loc.providers = Some(p);
                            }
                            if d == app.location_dir() {
                                let provider = app.dialogs.last().filter(|x| x.purpose == "model" && !x.data["free"].as_bool().unwrap_or(false)).map(|x| x.data.get("provider").and_then(Value::as_str).map(str::to_string));
                                if let Some(provider) = provider {
                                    app.refresh_model_dialog(provider);
                                }
                            }
                            app.dirty = true;
                        }
                    },
                );
            }
            Catalog::Commands => fetch!(commands, commands),
            Catalog::Skills => fetch!(skills, skills),
            Catalog::Mcp => fetch!(mcp, mcp),
            Catalog::References => fetch!(references, references),
            Catalog::Integrations => {
                let d2 = d.clone();
                self.spawn(async move { c.integrations(Some(&d2)).await }, move |app, r| {
                    if let Ok(v) = r {
                        app.store.location_mut(&d).integrations = Some(v);
                        app.integration_catalog_changed(&d);
                        app.dirty = true;
                    }
                });
            }
            Catalog::Vcs => fetch!(vcs, vcs),
            Catalog::UsageLimits => {
                let d2 = d.clone();
                self.spawn(async move { c.usage_limits(Some(&d2)).await }, move |app, r| {
                    // A failed load keeps what was loaded before (`load` swallows errors).
                    if let Ok(v) = r {
                        app.store.location_mut(&d).usage_limits = Some(v);
                        app.usage_limits_changed();
                        app.dirty = true;
                    }
                });
            }
            Catalog::Shells => {
                let d2 = d.clone();
                self.spawn(async move { c.shell_list(Some(&d2)).await }, move |app, r| {
                    if let Ok(v) = r {
                        app.store.location_mut(&d).shells = v.into_iter().filter(|s| s.status == "running").collect();
                        app.dirty = true;
                    }
                });
            }
        }
    }

    // ---- event handling ----------------------------------------------------

    pub fn on_sse(&mut self, msg: SseMsg) {
        match msg {
            SseMsg::Status { status, .. } => {
                if status != self.connection {
                    self.connection_since = Instant::now();
                }
                self.connection = status;
                if status == ConnStatus::Connected && !self.ever_connected {
                    self.ever_connected = true;
                }
                self.dirty = true;
            }
            SseMsg::Event(ev) => self.on_event(*ev),
        }
    }

    pub fn on_event(&mut self, ev: Event) {
        let was_connected = ev.kind == "server.connected";
        let current_deleted = ev.kind == "session.deleted" && ev.session_id() == self.session_id();
        let deleted_title = if current_deleted { self.session().and_then(|s| s.title.clone()) } else { None };
        let fx = self.store.apply(&ev);
        self.run_effects(fx);
        self.turn_event(&ev);
        // A single escape arms the interrupt for the run it was pressed in: once that run stops, the next one
        // starts unarmed (2.4.5, #68085).
        if !self.running() {
            self.disarm_interrupt();
        }
        self.dirty = true;
        if was_connected {
            self.on_connected();
        }
        let matches_dir = ev.location.as_ref().is_none_or(|l| l.directory == self.location_dir() || l.directory == self.opts.directory);
        match ev.kind.as_str() {
            "tui.toast.show" if matches_dir => {
                let d = &ev.data;
                let mut t = Toast::new(d.get("variant").and_then(|v| v.as_str()).unwrap_or("info"), d.get("message").and_then(|v| v.as_str()).unwrap_or(""));
                if let Some(title) = d.get("title").and_then(|v| v.as_str()) {
                    t.title = Some(title.into());
                }
                if let Some(dur) = d.get("duration").and_then(|v| v.as_u64()) {
                    t.duration = dur;
                }
                self.toast(t);
            }
            "tui.command.execute" if matches_dir => {
                if let Some(cmd) = ev.data.get("command").and_then(|v| v.as_str()) {
                    self.run_command(cmd, None);
                }
            }
            "tui.session.select" if matches_dir => {
                if let Some(id) = ev.data.get("sessionID").and_then(|v| v.as_str()) {
                    self.navigate(Route::Session(id.to_string()));
                }
            }
            "plugin.updated" => self.plugins_updated(),
            "tui.prompt.append" if matches_dir => {
                if let Some(text) = ev.data.get("text").and_then(|v| v.as_str()) {
                    self.editor.insert(text);
                    self.editor.buffer_end();
                }
            }
            "session.deleted" if current_deleted => {
                self.navigate(Route::Home);
                let msg = match deleted_title {
                    Some(t) => format!("Session \"{t}\" was deleted"),
                    None => "The current session was deleted".to_string(),
                };
                self.info(&msg);
            }
            "session.renamed" => {
                if ev.session_id() == self.session_id() {
                    self.epilogue_update();
                }
            }
            "permission.asked" => {
                // A request a policy marks `required` is never auto-accepted (2.4.5, #67687).
                let required = ev.data.pointer("/metadata/required").and_then(|r| r.as_bool()) == Some(true);
                if self.autoaccept && !required {
                    let sid = ev.session_id().unwrap_or("").to_string();
                    let rid = ev.str("id").unwrap_or("").to_string();
                    let c = self.client.clone();
                    self.spawn(async move { c.permission_reply(&sid, &rid, "once", None).await }, |_, _| {});
                } else {
                    crate::attention::notify(self, "permission", "Permission needs input", None);
                }
            }
            "form.created" => {
                let title = ev.data.pointer("/form/title").and_then(|t| t.as_str()).map(|s| s.to_string());
                crate::attention::notify(self, "question", "Input needs response", title.as_deref());
            }
            "session.execution.succeeded" | "session.execution.interrupted" => {
                if ev.kind == "session.execution.succeeded"
                    && let Some(sid) = ev.session_id()
                {
                    let sid = sid.to_string();
                    self.usage_turn_ended(&sid);
                }
                let child = ev.session_id().and_then(|s| self.store.session(s)).is_some_and(|s| s.parent_id.is_some());
                // A running subagent's report wakes the session again, so it isn't done yet. Only direct
                // children count (`hasRunningChild`); subagent sounds stay as they were.
                if ev.kind == "session.execution.succeeded"
                    && !child
                    && let Some(sid) = ev.session_id()
                    && self.store.family_of(sid).iter().any(|c| {
                        c != sid && self.store.session(c).and_then(|s| s.parent_id.as_deref()) == Some(sid) && self.store.status(c) == "running"
                    })
                {
                    return;
                }
                crate::attention::notify(self, if child { "subagent_done" } else { "done" }, "Session done", None);
            }
            "session.execution.failed" => {
                let msg = ev.data.pointer("/error/message").and_then(|m| m.as_str()).unwrap_or("Session failed").to_string();
                // The free-limit and Go notices in the transcript replace the toast and the notification.
                let free_limit =
                    matches!(ev.data.pointer("/error/type").and_then(|t| t.as_str()), Some("provider.free-limit" | "provider.go-limit" | "provider.go-access"));
                if !free_limit {
                    crate::attention::notify(self, "error", &msg, None);
                    if ev.session_id().and_then(|s| self.store.session(s)).is_none_or(|s| s.parent_id.is_none()) {
                        self.toast(Toast::new("error", msg).title("Session failed"));
                    }
                }
            }
            "session.step.failed" => self.free_limit_hit(&ev),
            goal::CHANGED => self.goal_event(&ev.data),
            "credential.switched" => {
                // The active credential moved to the front: an open account manager follows.
                let dirs: Vec<String> = self.store.locations.keys().cloned().collect();
                for dir in dirs {
                    self.integration_catalog_changed(&dir);
                }
            }
            // `promptPulses`: a prompt queued into a tabbed session in the background flashes its tab.
            "session.inbox.enqueued" if self.config.tabs_enabled() && ev.data.pointer("/item/type").and_then(|t| t.as_str()) == Some("user") => {
                if let Some(sid) = ev.session_id() {
                    let root = self.store.root(sid);
                    let current = self.session_id().map(|s| self.store.root(s));
                    if current.as_deref() != Some(root.as_str()) && self.tabs.contains(&root) {
                        *self.prompt_pulses.entry(root).or_default() += 1;
                    }
                }
            }
            // `persistent-pty.updated` (2.2.5): a rename from another client refreshes the terminal titles.
            "persistent-pty.added" | "persistent-pty.removed" | "persistent-pty.updated" => {
                if let Some(sid) = ev.session_id() {
                    let sid = sid.to_string();
                    if self.terminal_lists.contains_key(&sid) {
                        self.refresh_terminals(&sid);
                    }
                }
            }
            "mcp.status.changed" => {}
            _ => {}
        }
    }

    fn on_connected(&mut self) {
        self.sync_location();
        self.goal_reconnected();
        self.client_mcp_sync();
        let c = self.client.clone();
        self.terminal_check.send_replace(false);
        self.spawn(async move { c.info().await }, |app, r| {
            app.terminals_available = match r {
                Ok(info) => info.pointer("/capabilities/persistentPty") != Some(&Value::Bool(false)),
                Err(_) => false,
            };
            app.terminal_check.send_replace(true);
            if app.terminals_available {
                if let Some(sid) = app.session_id().map(|s| s.to_string()) {
                    app.refresh_terminals(&sid);
                }
            }
        });
        if let Some(id) = self.session_id().map(|s| s.to_string()) {
            self.store.loaded.retain(|k| !k.ends_with(&id));
            self.sync_session(&id);
        }
        // Initial session list for the session list dialog and tabs.
        let c = self.client.clone();
        let dir = self.opts.directory.clone();
        self.spawn(
            async move { c.session_list(&[("limit", "50".into()), ("order", "desc".into()), ("parentID", "null".into()), ("directory", dir)]).await },
            |app, r| {
                if let Ok(page) = r {
                    for s in page.data {
                        if !app.store.sessions.contains_key(&s.id) {
                            app.store.remember(s);
                        }
                    }
                    app.dirty = true;
                }
            },
        );
        self.pins_requested.clear();
        self.sync_pins();
        for t in self.tabs.clone() {
            if !self.store.sessions.contains_key(&t) {
                self.fetch_session(&t);
            }
        }
        self.post_mount();
    }

    /// `--continue` / `--session --fork` post-mount navigation (once).
    fn post_mount(&mut self) {
        if self.prompt_sent {
            return;
        }
        self.prompt_sent = true;
        // Release highlights once after an update (none are embedded; the version is recorded).
        if self.claim_highlights() {
            self.dirty = true;
        }
        if let Some(m) = &self.opts.model
            && !m.contains('/')
        {
            let m = m.clone();
            self.toast(Toast::new("warning", format!("Invalid model format: {m}")).duration(3000));
        }
        if self.opts.should_continue() {
            let c = self.client.clone();
            let dir = self.opts.directory.clone();
            let fork = self.opts.fork;
            self.spawn(
                async move {
                    let page = c.session_list(&[("limit", "1".into()), ("order", "desc".into()), ("parentID", "null".into()), ("archived", "false".into()), ("directory", dir)]).await?;
                    let Some(first) = page.data.into_iter().next() else { return Ok(None) };
                    if fork {
                        return Ok(Some(c.session_fork(&first.id, None).await?));
                    }
                    Ok(Some(first))
                },
                |app, r| match r {
                    Ok(Some(s)) => {
                        let id = s.id.clone();
                        app.store.remember(s);
                        app.finish_startup(Some(id));
                    }
                    Ok(None) => app.finish_startup(None),
                    Err(e) => {
                        app.toast_error(&e);
                        app.finish_startup(None);
                    }
                },
            );
        } else if let (Some(id), true) = (self.opts.session.clone(), self.opts.fork) {
            let c = self.client.clone();
            self.spawn(async move { c.session_fork(&id, None).await }, |app, r| match r {
                Ok(s) => {
                    let id = s.id.clone();
                    app.store.remember(s);
                    app.finish_startup(Some(id));
                }
                Err(e) => {
                    app.toast_error(&e);
                    app.finish_startup(None);
                }
            });
        }
    }

    /// `finishStartup`: the session `--continue` or `--session --fork` resolved to opens with the startup prompt;
    /// without one (no session yet, or the lookup or fork failed) Home opens with the prompt in its composer, not
    /// sent.
    fn finish_startup(&mut self, sid: Option<String>) {
        self.resolving = false;
        self.dirty = true;
        match sid {
            Some(id) => {
                self.navigate(Route::Session(id.clone()));
                self.seed_startup_prompt(&id);
            }
            None => {
                self.navigate(Route::Home);
                if let Some(p) = self.startup_prompt.take() {
                    self.set_editor(&crate::state::PromptInfo { text: p, ..Default::default() });
                }
            }
        }
    }

    /// Puts a prompt in the composer (`restoreExtmarksFromPrompt`): the kept images it names get a new grace window
    /// and go back to their bytes, as pasted (2.5.1, `keepPromptMedia` and `readKeptImages`).
    pub fn set_editor(&mut self, prompt: &crate::state::PromptInfo) {
        let mut prompt = prompt.clone();
        if let Some(state) = self.history.state_dir() {
            crate::state::prompt_media::keep_prompt_media(&prompt, state);
        }
        crate::state::prompt_media::read_kept_images(&mut prompt);
        self.editor.set(&prompt);
    }

    /// The session `--continue` or `--session --fork` opened takes the startup prompt.
    fn seed_startup_prompt(&mut self, sid: &str) {
        let Some(p) = self.startup_prompt.take() else { return };
        if self.session_id() != Some(sid) {
            return;
        }
        self.set_editor(&crate::state::PromptInfo { text: p.clone(), ..Default::default() });
        self.startup_submit = Some((Some(sid.to_string()), p));
    }

    /// Submit the startup prompt once everything submit needs has loaded: the catalogs, an agent and a model, and
    /// in a session its transcript. An edited prompt is not submitted.
    fn startup_submit_tick(&mut self) {
        let Some((target, text)) = self.startup_submit.clone() else { return };
        if self.session_id().map(str::to_string) != target || self.editor.text != text || !self.prompt_active() {
            return;
        }
        if self.loc().is_none_or(|l| l.models.is_none() || l.providers.is_none() || l.agents.is_none()) {
            return;
        }
        if self.current_agent().is_none() || self.current_model().is_none() {
            return;
        }
        if let Some(sid) = &target
            && !self.store.loaded.contains(&format!("session.message:{sid}"))
        {
            return;
        }
        self.startup_submit = None;
        self.submit("steer");
    }

    /// Periodic work: toasts, leader timeout, interrupt reset, shell polling.
    pub fn tick(&mut self) {
        self.frame += 1;
        self.watch_config();
        self.watch_stash();
        self.timeline_load();
        self.client_mcp_sync();
        self.usage_tick();
        self.goal_tick();
        self.startup_submit_tick();
        if let Some(t) = &self.toast
            && let Some(shown) = t.shown
            && shown.elapsed() >= Duration::from_millis(t.duration)
        {
            self.toast = None;
            if !self.toast_queue.is_empty() {
                let next = self.toast_queue.remove(0);
                self.toast(next);
            }
            self.dirty = true;
        }
        if let Some(d) = self.pending_deadline
            && Instant::now() >= d
        {
            self.pending_keys.clear();
            self.pending_deadline = None;
            self.dirty = true;
        }
        if self.interrupt_at.is_some() && !self.running() {
            self.disarm_interrupt();
        }
        if let Some(at) = self.interrupt_at
            && at.elapsed() >= Duration::from_millis(5000)
        {
            self.interrupt = 0;
            self.interrupt_at = None;
            self.dirty = true;
        }
        self.turn_tick();
        if self.theme_needs_reload() {
            self.reload_theme();
        }
    }

    fn theme_needs_reload(&self) -> bool {
        false
    }

    /// A terminal palette reply (`4;N;rgb:…`, `10;…`, `11;…`) that arrived after the startup probe: OpenTUI 0.9.4
    /// emits `palette` again for it, and the theme context applies it (`handlePalette`): the color joins the system
    /// palette, which, once usable, sets the mode (unless locked) and re-themes the system theme.
    pub fn on_palette_reply(&mut self, body: &str) {
        let reply = crate::terminal::parse_replies(&format!("\x1b]{body}\x07"));
        let mut colors = self
            .late_palette
            .take()
            .or_else(|| self.themes.system_palette().cloned())
            .unwrap_or_else(|| crate::theme::TerminalColors { palette: vec![None; 16], ..Default::default() });
        let mut changed = false;
        for (i, c) in reply.palette.into_iter().enumerate() {
            if c.is_some() {
                if colors.palette.len() <= i {
                    colors.palette.resize(i + 1, None);
                }
                changed |= colors.palette[i] != c;
                colors.palette[i] = c;
            }
        }
        if reply.default_foreground.is_some() {
            changed |= colors.default_foreground != reply.default_foreground;
            colors.default_foreground = reply.default_foreground;
        }
        if reply.default_background.is_some() {
            changed |= colors.default_background != reply.default_background;
            colors.default_background = reply.default_background;
        }
        if !colors.usable() {
            self.late_palette = Some(colors);
            return;
        }
        if !changed {
            return;
        }
        if self.themes.lock.is_none()
            && let Some(m) = crate::theme::terminal_mode(&colors)
        {
            self.themes.set_mode(m);
        }
        self.themes.set_system_palette(Some(colors.clone()));
        self.keyed.update("system-theme", |v| *v = serde_json::json!({ "colors": colors }));
        self.reload_theme();
    }

    pub fn reload_theme(&mut self) {
        self.style_epoch += 1;
        self.syntax = SyntaxStyle::from_theme(&self.themes.current);
        self.thinking_syntax = SyntaxStyle::muted(&self.themes.current);
        let errors = std::mem::take(&mut self.themes.errors);
        for (name, msg) in errors {
            self.toast(Toast::new("error", msg).title(format!("Failed to load theme: {name}")));
        }
        self.dirty = true;
    }

    pub fn set_theme(&mut self, name: &str, persist: bool) -> bool {
        if !self.themes.set(name) {
            return false;
        }
        if persist {
            // "opencode2" is saved as the theme it names.
            let name = self.themes.active.clone();
            self.config.set("theme.name", Some(Value::String(name)));
        }
        self.reload_theme();
        true
    }

    /// Whether any animation needs periodic redraws.
    pub fn animating(&self) -> bool {
        self.running() || self.toast.is_some() || self.pending_deadline.is_some() || self.connection != ConnStatus::Connected
            || self.migration.is_some()
            || self.resolving
            || self.startup_loading_shown.is_some()
            // The jobs tab counts its jobs' time each second.
            || self.composer.as_ref().is_some_and(|c| c.tab == "jobs")
            || self.store.active.values().any(|v| *v)
            || !self.busy.is_empty()
            || self.transcript_pending()
            || self.tab_fx_animating()
            || self.view_retry.0.is_some()
            || self.dialogs.last().is_some_and(|d| match &d.body {
                crate::ui::dialog::Body::GoUpsell(g) => crate::ui::go_upsell::animating(g, ratatui::layout::Rect::new(0, 0, self.size.0, self.size.1)),
                _ => false,
            })
    }

    pub fn spinner_frame(&self) -> &'static str {
        let i = (self.start.elapsed().as_millis() / 80) as usize % 10;
        crate::ui::text::SPINNER_FRAMES[i]
    }

    pub fn now(&self) -> i64 {
        self.clock.unwrap_or_else(now_ms)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod dialog_tests;
#[cfg(test)]
mod panel_tests;
#[cfg(test)]
mod free_limit_tests;
#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod data_tests;
#[cfg(test)]
mod location_tests;
#[cfg(test)]
mod session_list_tests;
#[cfg(test)]
mod todo_tests;
#[cfg(test)]
mod update_tests;
#[cfg(test)]
mod fuzz_tests;
#[cfg(test)]
mod usage_tests;
#[cfg(test)]
mod catchup225_tests;
#[cfg(test)]
mod catchup227_tests;
#[cfg(test)]
mod catchup230_tests;
#[cfg(test)]
mod catchup231_tests;
#[cfg(test)]
mod perf;
#[cfg(test)]
mod media_tests;
#[cfg(test)]
mod images_tests;
#[cfg(test)]
mod catchup241_tests;
#[cfg(test)]
mod catchup243_tests;
#[cfg(test)]
mod catchup245_tests;
#[cfg(test)]
mod catchup246_tests;
#[cfg(test)]
mod catchup251_tests;
#[cfg(test)]
mod catchup264_tests;
#[cfg(test)]
mod catchup264_signin_tests;
#[cfg(test)]
mod catchup267_tests;
#[cfg(test)]
mod opentui094_tests;
#[cfg(test)]
mod new_designs_tests;
#[cfg(test)]
mod find_tests;
#[cfg(test)]
mod experiments264_tests;
