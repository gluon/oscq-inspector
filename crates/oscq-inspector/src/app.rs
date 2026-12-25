//! The window. Runs on the UI thread: never blocks, never does I/O. Network work goes out as
//! `Command`s, results come back as `Event`s drained at the top of every frame; file writes are
//! handed to the runtime.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use egui::text::LayoutJob;
use egui::{Color32, FontId, Key, Modifiers, RichText, TextFormat};
use oscq_core::model::parse_rgba_hex;
use oscq_core::osc::arg_from_text;
use oscq_core::{
    ArgType, Command, DiagnosticKind, Event, Origin, OscPath, PortSource, ServerId, ServiceKind,
    TypeSignature, TypeTag,
};
use oscq_discovery::{ManualEntry, ManualHistory};
use rosc::{OscColor, OscType};

use crate::config::{self, Config, Theme, WindowGeometry};
use crate::file_dialog::{Ask, Picker};
use crate::glyph;
use crate::json_view::{self, Line, Token};
use crate::map;
use crate::presets;
use crate::project::{self, Project};
use crate::rate::{INTERVAL, RateLimiter};
use crate::state::{
    AppState, ConnState, PeersSnapshot, PeersView, ServerEntry, TreeState, WsState, client_label,
};
use crate::style::{self, GRID, GROUP_GAP, ROW_H};
use crate::traffic;
use crate::tree::{self, Hit, NodeIndex, Row};
use crate::widget::{self, WidgetKind};

/// The application's name, wherever it is shown: the window title, the about box, the macOS
/// application menu.
pub const APP_NAME: &str = "OSCQuery Inspector";

/// Events applied per frame at most, so a flood cannot starve rendering.
const EVENTS_PER_FRAME: usize = 512;
/// Window geometry is saved once it has been stable this long.
const GEOMETRY_SETTLE: Duration = Duration::from_millis(500);
/// Where the user grants what the system is refusing. macOS asks once, per build of the
/// application: an update is a new identity to it, and its answer starts again as undecided.
#[cfg(target_os = "macos")]
const WHERE_TO_ALLOW: &str = "Allow OSCQuery Inspector in System Settings, Privacy & Security, Local Network. An update \
     is a new application to macOS, so it asks again.";
#[cfg(not(target_os = "macos"))]
const WHERE_TO_ALLOW: &str = "Check that this application may send on the local network, in the system's firewall or \
     network settings.";

/// The same place, said when queries are going out and nothing is answering. The system is not
/// refusing anything here, so nothing is asserted: it is where to look if a server is running
/// and this window cannot hear it.
#[cfg(target_os = "macos")]
const WHERE_TO_CHECK: &str = "If a server is running, check that OSCQuery Inspector is allowed in System Settings, \
     Privacy & Security, Local Network. An update is a new application to macOS, so it is listed \
     again.";
#[cfg(not(target_os = "macos"))]
const WHERE_TO_CHECK: &str = "If a server is running, check that this application may send and receive on the local \
     network, in the system's firewall or network settings.";

pub struct Backend {
    pub commands: flume::Sender<Command>,
    pub events: flume::Receiver<Event>,
    /// Runtime for file writes, so the UI thread never touches the disk.
    pub io: tokio::runtime::Handle,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SendReq {
    pub server_id: ServerId,
    pub path: OscPath,
    pub signature: TypeSignature,
    pub args: Vec<OscType>,
    /// Whether the node can be read back: a refresh after the send is pointless otherwise.
    pub readable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendMode {
    /// From a continuous widget being dragged: rate limited, no refresh.
    Drag,
    /// Commit, click, release: always sent, value refreshed after when the node is readable.
    Final,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Tree,
    Json,
    Traffic,
    /// The setup as the servers publish it (PRD 9.10).
    Map,
}

/// The servers a reading of `?PEERS` is asked of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeersScope {
    /// The selected server: what the tree's listener badges need.
    Selected,
    /// Every server: what the map draws.
    All,
}

enum Action {
    SelectServer(ServerId),
    Connect(ServerId),
    Disconnect(ServerId),
    /// The OSC port the user sets for a server whose port is inferred; `None` infers it again.
    SetOscPort(ServerId, Option<u16>),
    /// Drops a manual entry, its history line and its saved OSC port (PRD 9.1).
    RemoveManual(ServerId),
    /// Drops a discovered server that is no longer advertised from the list (PRD 9.1). It comes
    /// back if it is advertised again.
    ForgetStale(ServerId),
    /// Drops every discovered server that is no longer advertised (PRD 9.1).
    ForgetAllStale,
    /// Pins or unpins a path of the selected server (PRD 9.8).
    TogglePin(String),
    /// Captures the selected server into a preset slot, 1 to 16 (PRD 9.9).
    Capture(usize),
    /// Recalls a preset slot against the selected server.
    Recall(usize),
    /// Empties a preset slot (PRD 9.9).
    ClearSlot(usize),
    Toggle(String),
    SelectPath(String),
    Send(SendReq, SendMode),
    RefreshValue(String),
    RefreshTree(String),
    /// Reads `?PEERS` again, at the user's request (PRD 7.6).
    ReadPeers(PeersScope),
    Copy(String),
    /// An item of the File menu (PRD 9.11).
    File(FileJob),
}

/// The items of the File menu (PRD 9.11), the one place where anything is saved to a file or
/// read from one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileJob {
    SaveProject,
    OpenProject,
    ExportServers,
    ExportDocument,
    ExportTraffic,
    ExportPresets,
    ImportServers,
    ImportPresets,
}

impl FileJob {
    /// In the order of the menu, which the macOS application menu numbers its items by.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub const ALL: [FileJob; 8] = [
        FileJob::SaveProject,
        FileJob::OpenProject,
        FileJob::ExportServers,
        FileJob::ExportDocument,
        FileJob::ExportTraffic,
        FileJob::ExportPresets,
        FileJob::ImportServers,
        FileJob::ImportPresets,
    ];

    /// The item's label in its menu.
    pub fn label(self) -> &'static str {
        match self {
            FileJob::SaveProject => "Save Project…",
            FileJob::OpenProject => "Open Project…",
            FileJob::ExportServers | FileJob::ImportServers => "Server List…",
            FileJob::ExportDocument => "Document…",
            FileJob::ExportTraffic => "Traffic…",
            FileJob::ExportPresets | FileJob::ImportPresets => "Presets…",
        }
    }

    fn saves(self) -> bool {
        matches!(
            self,
            FileJob::SaveProject
                | FileJob::ExportServers
                | FileJob::ExportDocument
                | FileJob::ExportTraffic
                | FileJob::ExportPresets
        )
    }

    fn title(self) -> &'static str {
        match self {
            FileJob::SaveProject => "Save Project",
            FileJob::OpenProject => "Open Project",
            FileJob::ExportServers => "Export Server List",
            FileJob::ExportDocument => "Export Document",
            FileJob::ExportTraffic => "Export Traffic",
            FileJob::ExportPresets => "Export Presets",
            FileJob::ImportServers => "Import Server List",
            FileJob::ImportPresets => "Import Presets",
        }
    }

    fn filter(self) -> (&'static str, &'static [&'static str]) {
        match self {
            FileJob::SaveProject | FileJob::OpenProject => {
                ("OSCQuery Inspector project", &[project::PROJECT_EXT])
            }
            FileJob::ExportTraffic => ("Text", &["txt"]),
            _ => ("JSON", &["json"]),
        }
    }
}

/// What a file job came back with, from the runtime to the UI thread.
enum FileDone {
    Cancelled,
    Saved(PathBuf),
    Failed(String),
    /// A project read and checked, and where the one it replaces was kept.
    Project {
        project: Box<Project>,
        path: PathBuf,
        kept: Option<PathBuf>,
    },
    Servers {
        entries: Vec<ManualEntry>,
        skipped: usize,
        path: PathBuf,
    },
    Presets {
        presets: std::collections::BTreeMap<usize, presets::Preset>,
        path: PathBuf,
    },
}

#[derive(Default)]
struct RowsCache {
    key: Option<(ServerId, u64, u64, String, bool)>,
    rows: Vec<Row>,
}

#[derive(Default)]
struct FilterCache {
    key: Option<(ServerId, u64, String, bool)>,
    hits: Vec<Hit>,
    /// Names that two hits or more carry in different containers: only those show their path.
    ambiguous: HashSet<String>,
}

/// The paths the tree hides with writable nodes only, for one tree.
#[derive(Default)]
struct HiddenCache {
    key: Option<(ServerId, u64, bool)>,
    paths: HashSet<String>,
}

/// The text the JSON tab shows: its server, the version of the tree, the node selected.
type JsonKey = (ServerId, u64, Option<String>);

/// A text laid out for the JSON tab.
struct JsonDoc {
    exact: String,
    lines: Vec<Line>,
    note: Option<String>,
}

/// A text being laid out on the runtime. Dropped, it stops.
struct JsonJob {
    key: JsonKey,
    stop: Arc<AtomicBool>,
    /// The text, or closed without one: stopped, or failed.
    done: flume::Receiver<JsonDoc>,
}

impl Drop for JsonJob {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl JsonJob {
    fn start(
        ctx: &egui::Context,
        io: &tokio::runtime::Handle,
        key: JsonKey,
        source: JsonSource,
    ) -> Self {
        /// Closes the channel, then wakes the window, a panic of the layout included.
        struct Finish(Option<flume::Sender<JsonDoc>>, egui::Context);
        impl Drop for Finish {
            fn drop(&mut self) {
                self.0 = None;
                self.1.request_repaint();
            }
        }
        let (tx, done) = flume::bounded(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let finish = Finish(Some(tx), ctx.clone());
        io.spawn_blocking(move || {
            let (exact, note) = source.read();
            let Some(lines) = json_view::pretty_unless(&exact, &stopped) else {
                return;
            };
            if let Some(tx) = &finish.0 {
                let _ = tx.send(JsonDoc { exact, lines, note });
            }
        });
        Self { key, stop, done }
    }
}

/// What the JSON tab shows, laid out on the runtime: a large document takes seconds, to lay out
/// and to free alike, and the UI thread does neither (CLAUDE.md law 6).
#[derive(Default)]
struct JsonCache {
    /// `None` for a text that could not be laid out.
    shown: Option<(JsonKey, Option<JsonDoc>)>,
    /// One at a time: another text wanted meanwhile stops it, and starts once it has.
    job: Option<JsonJob>,
}

impl JsonCache {
    /// Brings the text towards the one of `key`, `source` saying where it is read. What is shown
    /// is always of the node selected; it may be of an older version of the tree while the new
    /// one is laid out.
    fn follow(
        &mut self,
        ctx: &egui::Context,
        io: &tokio::runtime::Handle,
        key: &JsonKey,
        source: impl FnOnce() -> JsonSource,
    ) {
        let same_node = |k: &JsonKey| (k.0, &k.2) == (key.0, &key.2);
        let mut let_go = Vec::new();
        if let Some(job) = &self.job {
            match job.done.try_recv() {
                Err(flume::TryRecvError::Empty) => {
                    if !same_node(&job.key) {
                        job.stop.store(true, Ordering::Relaxed);
                    }
                }
                Ok(doc) if same_node(&job.key) => {
                    let_go.extend(self.shown.replace((job.key.clone(), Some(doc))));
                    self.job = None;
                }
                Ok(doc) => {
                    let_go.push((job.key.clone(), Some(doc)));
                    self.job = None;
                }
                Err(flume::TryRecvError::Disconnected) => {
                    if !job.stop.load(Ordering::Relaxed) {
                        let_go.extend(self.shown.replace((job.key.clone(), None)));
                    }
                    self.job = None;
                }
            }
        }
        let_go.extend(self.shown.take_if(|(k, _)| !same_node(k)));
        if self.job.is_none() && self.shown.as_ref().is_none_or(|(k, _)| k != key) {
            self.job = Some(JsonJob::start(ctx, io, key.clone(), source()));
        }
        if let_go.iter().any(|(_, doc)| doc.is_some()) {
            io.spawn_blocking(move || drop(let_go));
        }
    }
}

#[derive(Default)]
struct View {
    tab: Tab,
    filter: String,
    prefix: String,
    selected_path: Option<String>,
    focus_filter: bool,
    focus_widget: bool,
    scroll_to_selected: bool,
    expanded_gen: u64,
    rows: RowsCache,
    hits: FilterCache,
    hidden: HiddenCache,
    json: JsonCache,
    text_buffers: std::collections::HashMap<String, TextBuffer>,
    /// Paths with a drag send not yet followed by its final send.
    drag_open: std::collections::HashSet<String>,
    /// Methods on the rows drawn this frame, the visible part of the listen set (PRD 7.4).
    visible_methods: Vec<String>,
    traffic_filter: String,
    traffic_dir: traffic::DirFilter,
    /// Blocks of the traffic log shown open, by the time they were logged.
    traffic_open: std::collections::HashSet<Instant>,
    manual_open: bool,
    manual_text: String,
    manual_error: Option<String>,
    /// The OSC port field of the status bar, and the server and port it was last filled from.
    osc_port_text: String,
    osc_port_shown: Option<(ServerId, u16)>,
    about_open: bool,
    /// A file dialog is open, or its file is being read or written: another waits for it.
    file_busy: bool,
    /// The folder of the file last chosen, where the next dialog opens. Of the session only.
    file_dir: Option<PathBuf>,
    /// The macOS application menu's About item opens the about box, and its File menu is there.
    #[cfg(target_os = "macos")]
    menu_installed: bool,
    note: Option<String>,
    geometry_dirty_since: Option<Instant>,
    /// When the map's next reading of every server is due, in the window's own time, while the
    /// map is the visible tab; `None` whenever it is not. The one timer of the application: it
    /// does not run behind another tab (PRD 7.6, 10).
    peers_due: Option<f64>,
    /// The server whose peers were read for the tree tab, since that tab was opened on it.
    tree_peers_for: Option<ServerId>,
    /// The metadata column of the tree as last drawn: narrowed to the flags, it holds no badge.
    tree_meta_w: Option<f32>,
    /// The part of the map in view, in the map's own coordinates, once it has been shown.
    map_scene: Option<egui::Rect>,
    /// The extent of the map the view was last fitted to, until the user moves the view.
    map_fitted: Option<egui::Rect>,
    map_moved: bool,
    /// The node lit on the map, by key, with its edges and its neighbours (PRD 9.10).
    map_focus: Option<String>,
    /// Positions set by hand on the map for the nodes whose identity lasts one connection, as
    /// fractions of the map's frame: kept for the session, never written (`map::Node::kept`).
    map_session: std::collections::HashMap<String, egui::Vec2>,
    /// The placement last computed, and what it was computed for: computed again when that
    /// changes, and on no other frame.
    map_arranged: Option<(MapKey, map::Arrangement)>,
    /// Bumped when the positions set by hand are let go: the placement is computed again.
    map_generation: u64,
    /// The preset slot last recalled, drawn inverted. Of the session only: PRD 9.7 fixes what
    /// the config file holds, and this is not in it.
    preset_recalled: Option<usize>,
}

/// What the map's placement depends on: the nodes, who they are and what they are called, the
/// edges, the canvas, and the release of the positions set by hand. A new reading that changes
/// none of it changes no place.
#[derive(Debug, Clone, PartialEq)]
struct MapKey {
    nodes: Vec<(String, String)>,
    edges: Vec<(usize, usize)>,
    canvas: [i32; 2],
    generation: u64,
}

struct Owned {
    runtime: tokio::runtime::Runtime,
    discovery: oscq_discovery::MdnsSdDiscovery,
}

/// The text of a field, kept between frames.
#[derive(Default)]
struct TextBuffer {
    text: String,
    /// The value the text was last taken from.
    from: String,
    /// The field typed into last. The same node has one in the tree and one in its pinned row.
    typed_in: Option<egui::Id>,
}

impl TextBuffer {
    /// Takes `value`, the node's as it is now, when it is not the one the text came from: the
    /// field shows what the server says, as every other widget does. A text being typed is left
    /// alone until the field loses the focus.
    fn follow(&mut self, ctx: &egui::Context, value: String) {
        if value == self.from {
            return;
        }
        let typing = self.text != self.from
            && self
                .typed_in
                .is_some_and(|id| ctx.memory(|m| m.has_focus(id)));
        if !typing {
            self.text.clone_from(&value);
            self.from = value;
        }
    }
}

/// What the window held of a node when a rename gave the node's name to another one.
///
/// A server that swaps two nodes with no name in between, as LiveOSCQuery does for a track
/// moved, renames `/1` to `/2` while `/2` is still held, then `/2` to `/1`: the second speaks of
/// the node that was at `/2` before the burst, not of the one the first has just put there.
struct Displaced {
    server_id: ServerId,
    /// The name taken.
    at: String,
    /// The pins at and below it. They stay in the config meanwhile, at the address they had.
    pins: Vec<String>,
    selected: Option<String>,
    text_buffers: std::collections::HashMap<String, TextBuffer>,
    drag_open: std::collections::HashSet<String>,
}

/// The network service of the application: under its own name, for the servers that take one
/// (PRD 7.6), reading trees up to the size `config` sets.
fn network_service(
    runtime: &tokio::runtime::Handle,
    events: flume::Sender<Event>,
    notify: oscq_core::Notify,
    config: &Config,
) -> flume::Sender<Command> {
    oscq_core::service::spawn_configured(runtime, events, notify, APP_NAME, config.http())
}

pub struct InspectorApp {
    state: AppState,
    backend: Backend,
    config: Config,
    config_dir: Option<PathBuf>,
    history: ManualHistory,
    view: View,
    limiter: RateLimiter<SendReq>,
    /// What stood at the names a burst of renames has given to other nodes, until the burst
    /// says where it goes.
    displaced: Vec<Displaced>,
    started: Instant,
    /// The wall clock time discovery began, as the server pane says it: "14:05".
    searching_since: String,
    io_tx: flume::Sender<String>,
    io_rx: flume::Receiver<String>,
    /// The open and save dialogs: the system's own, a fixed answer in the tests.
    picker: Picker,
    files_tx: flume::Sender<FileDone>,
    files_rx: flume::Receiver<FileDone>,
    owned: Option<Owned>,
    /// When `main` started, until the first frame reports the startup time.
    launched: Option<Instant>,
    /// The order the config's saves were asked in, so two in one frame land newest last.
    config_saves: Arc<config::SaveOrder>,
    /// The screenshot this launch was asked to write, with the `screenshot` feature only.
    #[cfg(feature = "screenshot")]
    shot: Option<crate::shot::Shot>,
}

impl InspectorApp {
    /// The application as it runs: network service and discovery on `runtime`.
    pub fn start(
        launched: Instant,
        ctx: egui::Context,
        runtime: tokio::runtime::Runtime,
        config: Config,
        config_warning: Option<String>,
        config_dir: Option<PathBuf>,
    ) -> Self {
        use oscq_discovery::{Discovery, DiscoveryEvent, MdnsSdDiscovery};
        let (events_tx, events_rx) = flume::unbounded();
        let repaint = ctx.clone();
        let notify: oscq_core::Notify = Arc::new(move || repaint.request_repaint());
        let commands =
            network_service(runtime.handle(), events_tx.clone(), notify.clone(), &config);
        let mut discovery = MdnsSdDiscovery::default();
        let mut startup_error = config_warning;
        match discovery.start() {
            Ok(rx) => {
                runtime.spawn(async move {
                    while let Ok(e) = rx.recv_async().await {
                        let event = match e {
                            DiscoveryEvent::Found(s) => Event::ServerFound(s),
                            DiscoveryEvent::Changed(s) => Event::ServerChanged(s),
                            DiscoveryEvent::Stale(s) => Event::ServerStale(s),
                            DiscoveryEvent::LocalNetwork(n) => Event::LocalNetwork(n),
                        };
                        if events_tx.send(event).is_err() {
                            break;
                        }
                        notify();
                    }
                });
            }
            Err(e) => {
                let reason = format!("mDNS discovery unavailable: {e}");
                // On the runtime: the UI thread does no I/O, logging included.
                let logged = reason.clone();
                runtime.spawn(async move {
                    tracing::warn!(target: "oscq_inspector::failure", "{logged}");
                });
                startup_error = Some(reason);
            }
        }
        let backend = Backend {
            commands,
            events: events_rx,
            io: runtime.handle().clone(),
        };
        let mut app = Self::with_backend(&ctx, backend, config, config_dir);
        app.picker = Picker::native();
        app.state.global_error = startup_error;
        app.owned = Some(Owned { runtime, discovery });
        app.launched = Some(launched);
        app
    }

    /// The application around a given backend, without discovery: used by `start` and tests.
    pub fn with_backend(
        ctx: &egui::Context,
        backend: Backend,
        config: Config,
        config_dir: Option<PathBuf>,
    ) -> Self {
        apply_theme(ctx, config.theme);
        style::apply(ctx);
        let history = ManualHistory::from_entries(
            config
                .manual_entries
                .iter()
                .filter_map(|s| ManualEntry::parse(s).ok()),
        );
        let (io_tx, io_rx) = flume::unbounded();
        let (files_tx, files_rx) = flume::unbounded();
        let mut app = Self {
            state: AppState::default(),
            backend,
            config,
            config_dir,
            history,
            view: View::default(),
            limiter: RateLimiter::new(INTERVAL),
            displaced: Vec::new(),
            started: Instant::now(),
            searching_since: clock_time(std::time::SystemTime::now()),
            io_tx,
            io_rx,
            picker: Picker::none(),
            files_tx,
            files_rx,
            owned: None,
            launched: None,
            config_saves: Arc::default(),
            #[cfg(feature = "screenshot")]
            shot: crate::shot::Shot::from_env(),
        };
        // Manual entries are known servers from the start.
        let entries: Vec<ManualEntry> = app.history.entries().cloned().collect();
        for e in entries.iter().rev() {
            app.state.add_manual(e.to_server());
        }
        // Restore the last selected server when it is a manual entry; a discovered one is
        // restored when discovery finds it.
        let last = app.config.last_selected.clone();
        if let Some(id) = app
            .state
            .servers
            .iter()
            .find(|e| Some(e.key()) == last)
            .map(|e| e.server.id)
        {
            app.act(ctx, Action::SelectServer(id));
        }
        app
    }

    /// What a launch is asked besides its config, as words separated by commas: `tree`, `json`,
    /// `traffic` and `map` open on that tab, `about` opens the about box, `connect-all` connects
    /// every known server instead of the selected one alone. For the real binary tests and for
    /// the screenshots, neither of which has a hand to click with; the variable
    /// `OSCQ_INSPECTOR_STARTUP` carries it, and nothing is kept of it. The tab is not in the
    /// config and must not be: PRD 9.7 fixes what the config file holds.
    pub fn startup(&mut self, ctx: &egui::Context, what: &str) {
        for word in what.split(',').map(str::trim) {
            match word {
                "tree" => self.view.tab = Tab::Tree,
                "json" => self.view.tab = Tab::Json,
                "traffic" => self.view.tab = Tab::Traffic,
                "map" => self.view.tab = Tab::Map,
                "about" => request_about(ctx),
                "connect-all" => {
                    let idle: Vec<ServerId> = self
                        .state
                        .servers
                        .iter()
                        .filter(|e| e.server.kind.connectable() && e.conn == ConnState::Idle)
                        .map(|e| e.server.id)
                        .collect();
                    for id in idle {
                        self.act(ctx, Action::Connect(id));
                    }
                }
                _ => {}
            }
        }
    }

    /// What a screenshot launch does to the window once it has settled, as words separated by
    /// commas, for the documentation images only (`crate::shot`, the `screenshot` feature).
    /// `select:HOST:PORT` selects a server, `expand:/PATH` opens a container, `pin:/PATH` pins a
    /// method, `capture:N` captures into slot N, `recall:N` recalls it and `clear:N` empties it. These are the actions
    /// of a hand that is not there; they go through `act`, so the window reaches exactly the
    /// state a click would leave it in.
    #[cfg(feature = "screenshot")]
    pub fn scripted(&mut self, ctx: &egui::Context, what: &str) {
        for word in what.split(',').map(str::trim).filter(|w| !w.is_empty()) {
            let (verb, rest) = word.split_once(':').unwrap_or((word, ""));
            match verb {
                "select" => {
                    if let Some(id) = self
                        .state
                        .servers
                        .iter()
                        .find(|e| e.key() == rest)
                        .map(|e| e.server.id)
                    {
                        self.act(ctx, Action::SelectServer(id));
                    }
                }
                "expand" => self.act(ctx, Action::Toggle(rest.to_owned())),
                "pin" => self.act(ctx, Action::TogglePin(rest.to_owned())),
                "capture" => {
                    if let Ok(n) = rest.parse() {
                        self.act(ctx, Action::Capture(n));
                    }
                }
                "recall" => {
                    if let Ok(n) = rest.parse() {
                        self.act(ctx, Action::Recall(n));
                    }
                }
                "clear" => {
                    if let Ok(n) = rest.parse() {
                        self.act(ctx, Action::ClearSlot(n));
                    }
                }
                // The words a launch already takes, so a script can open a tab as well.
                "about" | "connect-all" | "tree" | "json" | "traffic" | "map" => {
                    self.startup(ctx, word);
                }
                _ => {
                    tracing::warn!(target: "oscq_inspector::shot", "scripted {word:?}: no such word")
                }
            }
        }
    }

    /// One frame. Everything the window shows comes from here.
    pub fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Why this frame runs: where the previous pass asked for it. Costs nothing when off.
        tracing::trace!(
            target: "oscq_inspector::frame",
            causes = ?ctx.repaint_causes(),
            inputs = ?input_kinds(&ctx),
            "frame"
        );
        if let Some(t) = self.launched.take() {
            tracing::info!(
                target: "oscq_inspector::startup",
                "first frame {:.1} ms after launch",
                t.elapsed().as_secs_f64() * 1000.0
            );
        }
        #[cfg(target_os = "macos")]
        if !self.view.menu_installed {
            self.view.menu_installed = crate::macos_menu::install(&ctx);
        }
        if ctx.data_mut(|d| d.remove_temp::<bool>(about_request_id())) == Some(true) {
            self.view.about_open = true;
        }
        let mut file_jobs: Vec<FileJob> = ctx
            .data_mut(|d| d.remove_temp::<Option<FileJob>>(file_request_id()))
            .flatten()
            .into_iter()
            .collect();
        ctx.input_mut(|i| {
            if i.consume_shortcut(&egui::KeyboardShortcut::new(Modifiers::COMMAND, Key::S)) {
                file_jobs.push(FileJob::SaveProject);
            }
            if i.consume_shortcut(&egui::KeyboardShortcut::new(Modifiers::COMMAND, Key::O)) {
                file_jobs.push(FileJob::OpenProject);
            }
        });
        // The menu bar's item and its key may both arrive in one frame: one dialog.
        file_jobs.dedup();
        while let Ok(done) = self.files_rx.try_recv() {
            self.file_done(&ctx, done);
        }
        self.drain(&ctx);
        self.flush_limiter(&ctx);
        self.track_geometry(&ctx);
        while let Ok(note) = self.io_rx.try_recv() {
            self.view.note = Some(note);
        }

        let mut actions: Vec<Action> = file_jobs.into_iter().map(Action::File).collect();
        self.view.visible_methods.clear();
        // The side panes take what the centre leaves, so the centre keeps CENTRE_MIN whatever
        // the window width and however the panes were dragged: the server pane first, leaving
        // the work pane its default width, so that it is the one to narrow first; then the work
        // pane, from what the server pane took.
        let width = ui.available_width();
        let servers_max = (width - style::CENTRE_MIN - style::WORK_DEFAULT).max(style::SERVERS_MIN);
        let servers = egui::Panel::left("servers")
            .resizable(true)
            .default_size(56.0 * style::GRID)
            .size_range(style::SERVERS_MIN..=servers_max)
            .show(ui, |ui| self.server_pane(ui, &mut actions))
            .response
            .rect
            .width();
        let work_max = (width - servers - style::CENTRE_MIN).max(style::WORK_MIN);
        egui::Panel::bottom("status")
            .exact_size(style::ROW_H + 2.0 * style::GRID)
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::right("work")
            .resizable(true)
            .default_size(style::WORK_DEFAULT)
            .size_range(style::WORK_MIN..=work_max)
            .show(ui, |ui| self.work_pane(ui, &mut actions));
        egui::CentralPanel::default().show(ui, |ui| self.main_pane(ui, &mut actions));
        self.manual_modal(&ctx, &mut actions);
        self.about_modal(&ctx);
        for a in actions {
            self.act(&ctx, a);
        }
        self.sync_listens();
        self.read_peers_when_due(&ctx);
        #[cfg(feature = "screenshot")]
        if let Some(mut shot) = self.shot.take() {
            shot.tick(self, &ctx);
            self.shot = Some(shot);
        }
    }

    /// Asks the servers in `scope` for their peers: those connected that declare `PEERS`, and
    /// no other (PRD 7.6), each asked again only once its last answer is in.
    fn read_peers(&mut self, scope: PeersScope, quiet: bool) {
        let selected = self.state.selected;
        for e in &mut self.state.servers {
            let wanted = scope == PeersScope::All || selected == Some(e.server.id);
            if wanted && e.peers_readable() && !e.peers.asked {
                e.peers.asked = true;
                let _ = self.backend.commands.send(Command::RefreshPeers {
                    server_id: e.server.id,
                    quiet,
                });
            }
        }
    }

    /// PRD 7.6: `?PEERS` is read when a tab that shows it is opened on a server, and, while the
    /// map is the visible tab, on a timer. Never on a timer otherwise: this is the one place
    /// where the window asks to be woken at rest, and it does so only with the map in view.
    /// The timer's readings are quiet: their answers wait for the timer's next frame, so that
    /// a poll costs the window one frame whatever the number of servers.
    fn read_peers_when_due(&mut self, ctx: &egui::Context) {
        let tree_for = self
            .state
            .selected_entry()
            .filter(|e| self.view.tab == Tab::Tree && e.peers_readable())
            .map(|e| e.server.id);
        if tree_for != self.view.tree_peers_for {
            self.view.tree_peers_for = tree_for;
            if tree_for.is_some() {
                self.read_peers(PeersScope::Selected, false);
            }
        }
        // The map shows only with a server selected: see `main_pane`.
        if self.view.tab != Tab::Map || self.state.selected.is_none() {
            self.view.peers_due = None;
            return;
        }
        let (now, frame) = ctx.input(|i| (i.time, f64::from(i.predicted_dt)));
        let interval = self.config.peers_poll().as_secs_f64();
        // egui wakes the window one predicted frame before the time asked for (`Context::
        // request_repaint_after`): a reading falls due within two frames of its time, or the
        // frame that wakes for it would find it not due and ask for another, two frames per
        // interval where the budget allows one.
        let slack = (2.0 * frame).min(interval / 4.0);
        match self.view.peers_due {
            // The tab opens: every server at once, each shown as it answers.
            None => {
                self.read_peers(PeersScope::All, false);
                self.view.peers_due = Some(now + interval);
            }
            Some(due) if now + slack >= due => {
                self.read_peers(PeersScope::All, true);
                // On the timer's own beat, so that early wakes do not shorten it; after a long
                // gap, from now.
                let next = due + interval;
                self.view.peers_due = Some(if next > now + slack {
                    next
                } else {
                    now + interval
                });
            }
            Some(_) => {
                // A server that could not be read when the tab opened, connected since: its
                // first reading does not wait for the timer.
                let first: Vec<ServerId> = self
                    .state
                    .servers
                    .iter()
                    .filter(|e| {
                        e.peers_readable()
                            && !e.peers.asked
                            && e.peers.snapshot.is_none()
                            && e.peers.failure.is_none()
                    })
                    .map(|e| e.server.id)
                    .collect();
                for id in first {
                    if let Some(e) = self.state.entry_mut(id) {
                        e.peers.asked = true;
                    }
                    let _ = self.backend.commands.send(Command::RefreshPeers {
                        server_id: id,
                        quiet: false,
                    });
                }
            }
        }
        let wait = self
            .view
            .peers_due
            .map_or(interval, |due| (due - now).max(0.0));
        ctx.request_repaint_after(Duration::from_secs_f64(wait));
    }

    /// Keeps each connection's listens equal to its visible and pinned methods: `LISTEN` when a
    /// method appears, `IGNORE` when it leaves, none for containers (PRD 7.4). Commands go out
    /// only on a difference, so an idle frame sends nothing.
    fn sync_listens(&mut self) {
        let selected = self.state.selected;
        for e in &mut self.state.servers {
            let Some(t) = e.tree.as_ref().filter(|_| e.conn == ConnState::Connected) else {
                continue;
            };
            let mut wanted: std::collections::HashSet<&str> = self
                .config
                .pinned_paths
                .get(&e.key())
                .into_iter()
                .flatten()
                .filter(|p| t.node(p).is_some_and(|n| n.is_method()))
                .map(String::as_str)
                .collect();
            if selected == Some(e.server.id) {
                wanted.extend(self.view.visible_methods.iter().map(String::as_str));
            }
            let id = e.server.id;
            let gone: Vec<String> = e
                .listening
                .iter()
                .filter(|p| !wanted.contains(p.as_str()))
                .cloned()
                .collect();
            for path in gone {
                e.listening.remove(&path);
                let _ = self.backend.commands.send(Command::Ignore {
                    server_id: id,
                    path,
                });
            }
            for path in wanted {
                if !e.listening.contains(path) {
                    e.listening.insert(path.to_owned());
                    let _ = self.backend.commands.send(Command::Listen {
                        server_id: id,
                        path: path.to_owned(),
                    });
                }
            }
        }
    }

    fn drain(&mut self, ctx: &egui::Context) {
        let mut more = true;
        let mut pins_moved = false;
        for _ in 0..EVENTS_PER_FRAME {
            let Ok(event) = self.backend.events.try_recv() else {
                more = false;
                break;
            };
            let restore = match &event {
                Event::ServerFound(s)
                    if self.state.selected.is_none()
                        && self.config.last_selected.as_deref()
                            == Some(crate::state::host_port(s).as_str()) =>
                {
                    Some(s.id)
                }
                _ => None,
            };
            if let Event::PathRenamed {
                server_id,
                old,
                new,
            } = &event
            {
                pins_moved |= self.follow_rename(*server_id, old, new);
            } else {
                pins_moved |= self.end_renames(&event);
            }
            tracing::trace!(target: "oscq_inspector::event", kind = event_kind(&event));
            self.state.apply(event);
            // What an event could not settle without the server: a rename from a path this
            // tree did not hold, or one that found it parted from the server's.
            for (server_id, from_path) in self.state.reads.drain(..) {
                let _ = self.backend.commands.send(Command::RefreshTree {
                    server_id,
                    from_path,
                });
            }
            if let Some(id) = restore {
                self.act(ctx, Action::SelectServer(id));
            }
        }
        // The path index is rebuilt here, once for the frame's events: a burst of renames
        // changes the tree in place thousands of times.
        self.state.settle();
        if pins_moved {
            self.save_config(ctx);
        }
        if more {
            // More waiting: come back next frame rather than block this one.
            ctx.request_repaint();
        }
    }

    /// What the window holds of a node follows it when its server renames it: the selection,
    /// the text being typed into it, a drag being sent to it, and its pin, which is kept in the
    /// config. Returns whether a pin moved, so that the config is saved once for a burst.
    ///
    /// Called before the tree takes the rename, so that the tree still says whether another
    /// node holds the new name.
    fn follow_rename(&mut self, server_id: ServerId, old: &str, new: &str) -> bool {
        if old == new {
            return false;
        }
        let Some(e) = self.state.entry(server_id) else {
            return false;
        };
        let key = e.key();
        let taken = e.tree.as_ref().is_some_and(|t| t.root.at(new).is_some());
        let selected = self.state.selected == Some(server_id);
        // The node this rename speaks of: the one whose name was taken in this burst, if there
        // is one, and otherwise the one that is there.
        let speaks_of = self
            .displaced
            .iter()
            .position(|d| d.server_id == server_id && d.at == old)
            .map(|i| self.displaced.remove(i))
            .unwrap_or_else(|| self.held_at(server_id, &key, old));
        if taken {
            let d = self.held_at(server_id, &key, new);
            self.displaced
                .retain(|o| o.server_id != server_id || o.at != new);
            self.displaced.push(d);
        }
        let to = |p: &str| oscq_core::ws::renamed(p, old, new).unwrap_or_else(|| p.to_owned());
        if selected {
            if speaks_of.selected.is_some() && self.view.selected_path == speaks_of.selected {
                self.view.selected_path = speaks_of.selected.as_deref().map(to);
            }
            self.view
                .text_buffers
                .extend(speaks_of.text_buffers.into_iter().map(|(p, t)| (to(&p), t)));
            self.view
                .drag_open
                .extend(speaks_of.drag_open.iter().map(|p| to(p)));
        }
        let Some(pins) = self.config.pinned_paths.get_mut(&key) else {
            return false;
        };
        let mut any = false;
        for p in &speaks_of.pins {
            // Unpinned since, it is not there to move.
            if let Some(pin) = pins.iter_mut().find(|q| *q == p) {
                *pin = to(p);
                any = true;
            }
        }
        any
    }

    /// What the window holds at and below `at`. The text being typed and the drags are taken
    /// out of the view, whose tables have one place for each path; the rest is copied.
    fn held_at(&mut self, server_id: ServerId, key: &str, at: &str) -> Displaced {
        let within = |p: &str| oscq_core::ws::is_within(p, at);
        let mut d = Displaced {
            server_id,
            at: at.to_owned(),
            pins: self
                .config
                .pinned_paths
                .get(key)
                .into_iter()
                .flatten()
                .filter(|p| within(p))
                .cloned()
                .collect(),
            selected: None,
            text_buffers: Default::default(),
            drag_open: Default::default(),
        };
        if self.state.selected == Some(server_id) {
            d.selected = self.view.selected_path.clone().filter(|p| within(p));
            d.text_buffers = self
                .view
                .text_buffers
                .extract_if(|p, _| within(p))
                .collect();
            d.drag_open = self.view.drag_open.extract_if(|p| within(p)).collect();
        }
        d
    }

    /// Any other structure command, a tree or a subtree read since, or a change of the
    /// connection ends a burst of renames: a node whose name was taken and that no rename has
    /// spoken of since is gone, and its pin with it where the node that took the name has the
    /// same one. Returns whether a pin went.
    fn end_renames(&mut self, event: &Event) -> bool {
        if self.displaced.is_empty() {
            return false;
        }
        let (id, read) = match event {
            Event::PathAdded { server_id, .. }
            | Event::PathRemoved { server_id, .. }
            | Event::TreeLoaded { server_id, .. }
            | Event::TransportState { server_id, .. } => (*server_id, "/"),
            Event::SubtreeLoaded {
                server_id, path, ..
            } => (*server_id, path.as_str()),
            _ => return false,
        };
        let before = self.displaced.len();
        self.displaced
            .retain(|d| d.server_id != id || !oscq_core::ws::is_within(&d.at, read));
        if self.displaced.len() == before {
            return false;
        }
        let Some(pins) = self
            .state
            .entry(id)
            .map(|e| e.key())
            .and_then(|key| self.config.pinned_paths.get_mut(&key))
        else {
            return false;
        };
        let count = pins.len();
        let mut seen = std::collections::HashSet::new();
        pins.retain(|p| seen.insert(p.clone()));
        pins.len() != count
    }

    fn flush_limiter(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        for req in self.limiter.due(now) {
            self.dispatch(req, false);
        }
        if let Some(wait) = self.limiter.next_due(now) {
            ctx.request_repaint_after(wait);
        }
    }

    fn track_geometry(&mut self, ctx: &egui::Context) {
        let geometry = ctx.input(|i| {
            let v = i.viewport();
            match (v.outer_rect, v.inner_rect) {
                (Some(o), Some(inner)) => Some(WindowGeometry {
                    x: o.min.x,
                    y: o.min.y,
                    width: inner.width(),
                    height: inner.height(),
                }),
                _ => None,
            }
        });
        let Some(g) = geometry else {
            return;
        };
        if self.config.window == Some(g) {
            self.view.geometry_dirty_since = None;
            return;
        }
        let now = Instant::now();
        let since = *self.view.geometry_dirty_since.get_or_insert(now);
        let waited = now.saturating_duration_since(since);
        if waited >= GEOMETRY_SETTLE {
            self.config.window = Some(g);
            self.view.geometry_dirty_since = None;
            self.save_config(ctx);
        } else {
            ctx.request_repaint_after(GEOMETRY_SETTLE - waited);
        }
    }

    fn act(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::SelectServer(id) => {
                if self.state.selected != Some(id) {
                    self.state.selected = Some(id);
                    self.view.selected_path = None;
                }
                if let Some(e) = self.state.entry(id) {
                    self.config.last_selected = Some(e.key());
                    self.save_config(ctx);
                    let reconnect = matches!(
                        e.conn,
                        ConnState::Idle | ConnState::Disconnected | ConnState::Failed(_)
                    ) || (e.server.stale && e.conn != ConnState::Connecting);
                    if e.server.kind.connectable() && reconnect {
                        self.act(ctx, Action::Connect(id));
                    }
                }
            }
            Action::Connect(id) => {
                let Some(e) = self.state.entry_mut(id) else {
                    return;
                };
                match e.server.http_base() {
                    Some(url) => {
                        e.conn = ConnState::Connecting;
                        e.ws = WsState::Absent;
                        e.listening.clear();
                        // The port the user set, before the connection derives its destination.
                        if let Some(&port) = self.config.osc_ports.get(&e.key()) {
                            let _ = self.backend.commands.send(Command::SetOscPort {
                                server_id: id,
                                port: Some(port),
                            });
                        }
                        let _ = self.backend.commands.send(Command::Connect {
                            server_id: id,
                            http_base: url,
                        });
                    }
                    None => e.conn = ConnState::Failed("no usable address".to_owned()),
                }
            }
            Action::SetOscPort(id, port) => {
                let Some(key) = self.state.entry(id).map(|e| e.key()) else {
                    return;
                };
                match port {
                    Some(p) => self.config.osc_ports.insert(key, p),
                    None => self.config.osc_ports.remove(&key),
                };
                self.save_config(ctx);
                let _ = self.backend.commands.send(Command::SetOscPort {
                    server_id: id,
                    port,
                });
            }
            Action::RemoveManual(id) => {
                let Some(e) = self
                    .state
                    .entry(id)
                    .filter(|e| e.server.origin == Origin::Manual)
                else {
                    return;
                };
                let key = e.key();
                if let Ok(entry) = ManualEntry::parse(&key) {
                    self.history.forget(&entry);
                }
                self.config.manual_entries =
                    self.history.entries().map(ToString::to_string).collect();
                self.config.osc_ports.remove(&key);
                self.config
                    .map_positions
                    .retain(|p| p.node != format!("server {key}"));
                if self.config.last_selected.as_deref() == Some(key.as_str()) {
                    self.config.last_selected = None;
                }
                let _ = self
                    .backend
                    .commands
                    .send(Command::Disconnect { server_id: id });
                self.state.remove(id);
                if self.state.selected == Some(id) {
                    self.state.selected = None;
                    self.view.selected_path = None;
                }
                self.save_config(ctx);
            }
            Action::ForgetStale(id) => self.forget_stale(&[id]),
            Action::ForgetAllStale => {
                let ids: Vec<ServerId> = self
                    .state
                    .servers
                    .iter()
                    .filter(|e| forgettable(e))
                    .map(|e| e.server.id)
                    .collect();
                self.forget_stale(&ids);
            }
            Action::TogglePin(path) => {
                let Some(key) = self.state.selected_entry().map(|e| e.key()) else {
                    return;
                };
                let pins = self.config.pinned_paths.entry(key.clone()).or_default();
                match pins.iter().position(|p| *p == path) {
                    Some(i) => {
                        pins.remove(i);
                    }
                    None => pins.push(path),
                }
                if pins.is_empty() {
                    self.config.pinned_paths.remove(&key);
                }
                self.save_config(ctx);
            }
            Action::Capture(slot) => {
                let Some(e) = self.state.selected_entry() else {
                    return;
                };
                let Some(t) = e.tree.as_ref() else {
                    self.view.note = Some(format!("Slot {slot:02}: no tree to capture"));
                    return;
                };
                let key = e.key();
                let pinned = self
                    .config
                    .pinned_paths
                    .get(&key)
                    .cloned()
                    .unwrap_or_default();
                let c = presets::capture(&key, e.declared_name(), t, e.value_supported(), &pinned);
                let scope = if pinned.is_empty() {
                    "writable"
                } else {
                    "pinned"
                };
                let mut note = format!(
                    "Slot {slot:02}: {} {scope} methods captured",
                    c.preset.values.len()
                );
                if c.skipped > 0 {
                    // Both reasons, since the count cannot tell them apart: a method with no
                    // value, and one whose type a preset cannot hold.
                    note.push_str(&format!(
                        ", {} skipped for no value or a type a preset cannot hold",
                        c.skipped
                    ));
                }
                self.view.note = Some(note);
                self.config.presets.insert(slot, c.preset);
                self.save_config(ctx);
            }
            Action::Recall(slot) => self.recall(slot),
            Action::ClearSlot(slot) => {
                if self.config.presets.remove(&slot).is_none() {
                    return;
                }
                // The mark of the slot last recalled goes with it: an empty slot drawn
                // inverted would say it holds what was just thrown away (law 1).
                if self.view.preset_recalled == Some(slot) {
                    self.view.preset_recalled = None;
                }
                self.view.note = Some(format!("Slot {slot:02} cleared"));
                self.save_config(ctx);
            }
            Action::Disconnect(id) => {
                let _ = self
                    .backend
                    .commands
                    .send(Command::Disconnect { server_id: id });
            }
            Action::Toggle(path) => {
                let Some(id) = self.state.selected else {
                    return;
                };
                let Some(t) = self.state.entry_mut(id).and_then(|e| e.tree.as_mut()) else {
                    return;
                };
                self.view.expanded_gen += 1;
                if !t.expanded.remove(&path) {
                    t.expanded.insert(path.clone());
                    // Values are fetched on expand: one request for the whole subtree, which
                    // also loads a subtree the server did not include.
                    if t.fetched.insert(path.clone()) {
                        let _ = self.backend.commands.send(Command::RefreshTree {
                            server_id: id,
                            from_path: path,
                        });
                    }
                }
            }
            Action::SelectPath(p) => self.view.selected_path = Some(p),
            Action::Send(req, mode) => {
                let now = Instant::now();
                let key = req.path.as_str().to_owned();
                match mode {
                    SendMode::Drag => {
                        if let Some(r) = self.limiter.offer(now, &key, req.clone()) {
                            self.dispatch(r, false);
                        } else {
                            self.mark_pending(&req);
                        }
                    }
                    SendMode::Final => {
                        let r = self.limiter.finish(now, &key, req);
                        let refresh = r.readable && !self.value_pushed(&r);
                        self.dispatch(r, refresh);
                    }
                }
                if let Some(wait) = self.limiter.next_due(now) {
                    ctx.request_repaint_after(wait);
                }
            }
            Action::RefreshValue(path) => {
                if let Some(id) = self.state.selected {
                    let _ = self.backend.commands.send(Command::RefreshValue {
                        server_id: id,
                        path,
                    });
                }
            }
            Action::RefreshTree(path) => {
                if let Some(id) = self.state.selected {
                    let _ = self.backend.commands.send(Command::RefreshTree {
                        server_id: id,
                        from_path: path,
                    });
                }
            }
            Action::ReadPeers(scope) => {
                self.read_peers(scope, false);
                // The timer counts from this reading.
                if self.view.peers_due.is_some() {
                    let now = ctx.input(|i| i.time);
                    self.view.peers_due = Some(now + self.config.peers_poll().as_secs_f64());
                }
            }
            Action::Copy(text) => ctx.copy_text(text),
            Action::File(job) => self.start_file(ctx, job),
        }
    }

    /// Whether the server pushes this method's value: listened to on a WebSocket that has
    /// notified. Then a refresh after a send is redundant (PRD 7.4 fetches after a send only
    /// without a WebSocket); on a socket that never sent anything (Max 9) it is still needed.
    fn value_pushed(&self, req: &SendReq) -> bool {
        self.state
            .entry(req.server_id)
            .is_some_and(|e| e.ws == WsState::Live && e.listening.contains(req.path.as_str()))
    }

    fn mark_pending(&mut self, req: &SendReq) {
        if let Some(t) = self
            .state
            .entry_mut(req.server_id)
            .and_then(|e| e.tree.as_mut())
        {
            t.pending
                .insert(req.path.as_str().to_owned(), req.args.clone());
        }
    }

    fn dispatch(&mut self, req: SendReq, refresh_after: bool) {
        self.mark_pending(&req);
        let _ = self.backend.commands.send(Command::SendOsc {
            server_id: req.server_id,
            path: req.path,
            signature: req.signature,
            args: req.args,
            refresh_after,
        });
    }

    /// Sends a preset slot to the selected server at once, as one block (PRD 9.9).
    fn recall(&mut self, slot: usize) {
        let Some(preset) = self.config.presets.get(&slot).cloned() else {
            return;
        };
        let Some(e) = self.state.selected_entry() else {
            return;
        };
        let id = e.server.id;
        if let Some(reason) = e.send_blocked() {
            self.view.note = Some(format!(
                "Slot {slot:02} not recalled: cannot send: {reason}"
            ));
            // Nothing was sent, so no slot is shown as the one last recalled.
            return;
        }
        let Some(t) = e.tree.as_ref() else {
            return;
        };
        let other = (preset.server != e.key()).then(|| preset.server_name.clone());
        let r = presets::recall(&preset, t, e.value_supported());
        let mut messages = Vec::with_capacity(r.messages.len());
        for m in r.messages {
            let req = SendReq {
                server_id: id,
                path: m.path,
                signature: m.signature,
                args: m.args,
                readable: m.readable,
            };
            let refresh_after = req.readable && !self.value_pushed(&req);
            self.mark_pending(&req);
            messages.push(oscq_core::BlockMessage {
                path: req.path,
                signature: req.signature,
                args: req.args,
                refresh_after,
            });
        }
        let mut note = format!("Slot {slot:02} recalled: {} sent", messages.len());
        if r.unmatched > 0 {
            note.push_str(&format!(", {} not found on this server", r.unmatched));
        }
        if let Some(name) = other {
            note.push_str(&format!(" (captured on {name})"));
        }
        self.view.note = Some(note);
        // The slot the window shows as the one last recalled: set once the recall has run, so
        // that it marks what was actually sent and not what was asked for (CLAUDE.md law 1).
        self.view.preset_recalled = Some(slot);
        if !messages.is_empty() {
            let _ = self.backend.commands.send(Command::SendBlock {
                server_id: id,
                label: format!("preset {slot:02}"),
                messages,
            });
        }
    }

    fn save_config(&self, ctx: &egui::Context) {
        let Some(dir) = self.config_dir.clone() else {
            return;
        };
        let bytes = self.config.to_bytes();
        let tx = self.io_tx.clone();
        let ctx = ctx.clone();
        // The number is taken here, on the UI thread, so the saves are numbered in the order the
        // window asked for them and not in the order their threads happen to run.
        let saves = Arc::clone(&self.config_saves);
        let seq = saves.take();
        self.backend.io.spawn_blocking(move || {
            let path = config::config_path(&dir);
            if let Err(e) = saves.write(&path, &bytes, seq) {
                let reason = format!("config not saved to {}: {e}", path.display());
                tracing::warn!(target: "oscq_inspector::failure", "{reason}");
                let _ = tx.send(reason);
                ctx.request_repaint();
            }
        });
    }

    /// Drops discovered servers no longer advertised, with their connection, tree and traffic.
    /// Their saved settings (OSC port, pins, map place) are kept: they are keyed by host and
    /// port, and the server may be advertised again. A server that is not stale is left alone.
    fn forget_stale(&mut self, ids: &[ServerId]) {
        for &id in ids {
            if !self.state.entry(id).is_some_and(forgettable) {
                continue;
            }
            let _ = self
                .backend
                .commands
                .send(Command::Disconnect { server_id: id });
            self.state.remove(id);
            if self.state.selected == Some(id) {
                self.state.selected = None;
                self.view.selected_path = None;
            }
        }
    }

    /// What a save job writes and the name its dialog proposes, taken now, on the UI thread,
    /// as the window holds them; or why there is nothing to write.
    fn file_contents(&self, job: FileJob) -> Result<(String, Vec<u8>), String> {
        let stamp = file_stamp(SystemTime::now(), false);
        let selected = || {
            self.state
                .selected_entry()
                .ok_or_else(|| "No server selected".to_owned())
        };
        match job {
            FileJob::SaveProject => Ok((
                format!("project-{stamp}.{}", project::PROJECT_EXT),
                Project::of(&self.config).to_bytes(),
            )),
            FileJob::ExportServers if self.state.servers.is_empty() => {
                Err("No server in the list to export".to_owned())
            }
            FileJob::ExportServers => Ok((
                format!("servers-{stamp}.json"),
                servers_json(&self.state.servers).into_bytes(),
            )),
            FileJob::ExportDocument => {
                let e = selected()?;
                let t = e
                    .tree
                    .as_ref()
                    .ok_or_else(|| format!("{}: no document read yet", e.declared_name()))?;
                Ok((
                    format!("{}-{stamp}.json", file_stem(e.declared_name())),
                    t.raw.to_string().into_bytes(),
                ))
            }
            FileJob::ExportTraffic => {
                let e = selected()?;
                if e.traffic.is_empty() {
                    return Err(format!("{}: no traffic logged", e.declared_name()));
                }
                // The whole log, whatever the Traffic tab filters: the menu does not show the
                // filter, so it does not apply it.
                let all = e.traffic.view("", traffic::DirFilter::All);
                Ok((
                    format!("{}-traffic-{stamp}.txt", file_stem(e.declared_name())),
                    traffic::export(self.started, &all).into_bytes(),
                ))
            }
            FileJob::ExportPresets if self.config.presets.is_empty() => {
                Err("No preset to export".to_owned())
            }
            FileJob::ExportPresets => Ok((
                format!("presets-{stamp}.json"),
                project::presets_bytes(&self.config.presets),
            )),
            FileJob::OpenProject | FileJob::ImportServers | FileJob::ImportPresets => {
                Ok((String::new(), Vec::new()))
            }
        }
    }

    /// An item of the File menu (PRD 9.11): its dialog is asked for here, and answered, read
    /// and written on the runtime. One at a time.
    fn start_file(&mut self, ctx: &egui::Context, job: FileJob) {
        if self.view.file_busy {
            self.view.note = Some("A file dialog is already open".to_owned());
            return;
        }
        let (file_name, contents) = match self.file_contents(job) {
            Ok(c) => c,
            Err(reason) => {
                self.view.note = Some(reason);
                return;
            }
        };
        let exports = self.config_dir.as_ref().map(|d| d.join("exports"));
        // What Open Project replaces is taken now and kept before it is replaced.
        let keep = (job == FileJob::OpenProject)
            .then(|| (exports.clone(), Project::of(&self.config).to_bytes()));
        let answer = self.picker.ask(Ask {
            save: job.saves(),
            title: job.title(),
            file_name,
            filter: job.filter(),
            directory: self.view.file_dir.clone().or(exports),
        });
        self.view.file_busy = true;
        let tx = self.files_tx.clone();
        let ctx = ctx.clone();
        self.backend.io.spawn(async move {
            let done = match answer.await {
                None => FileDone::Cancelled,
                Some(path) => {
                    tokio::task::spawn_blocking(move || run_file_job(job, path, contents, keep))
                        .await
                        .unwrap_or_else(|e| FileDone::Failed(format!("file job stopped: {e}")))
                }
            };
            let _ = tx.send(done);
            ctx.request_repaint();
        });
    }

    /// What a file job came back with, applied on the UI thread.
    fn file_done(&mut self, ctx: &egui::Context, done: FileDone) {
        self.view.file_busy = false;
        let path = match &done {
            FileDone::Saved(p) => Some(p),
            FileDone::Project { path, .. }
            | FileDone::Servers { path, .. }
            | FileDone::Presets { path, .. } => Some(path),
            FileDone::Cancelled | FileDone::Failed(_) => None,
        };
        if let Some(dir) = path.and_then(|p| p.parent()) {
            self.view.file_dir = Some(dir.to_path_buf());
        }
        match done {
            FileDone::Cancelled => {}
            FileDone::Failed(reason) => self.view.note = Some(reason),
            FileDone::Saved(path) => self.view.note = Some(format!("Saved {}", path.display())),
            FileDone::Project {
                project,
                path,
                kept,
            } => {
                self.open_project(ctx, *project);
                self.view.note = Some(match kept {
                    Some(k) => format!(
                        "Opened {}. The project it replaced is kept in {}",
                        path.display(),
                        k.display()
                    ),
                    None => format!("Opened {}", path.display()),
                });
            }
            FileDone::Servers {
                entries,
                skipped,
                path,
            } => {
                let said = self.import_servers(ctx, entries, skipped);
                self.view.note = Some(format!("{}: {said}", path.display()));
            }
            FileDone::Presets { presets, path } => {
                let n = presets.len();
                self.config.presets = presets;
                // The mark of the slot last recalled says what was sent; the slot now holds
                // something else (CLAUDE.md law 1).
                self.view.preset_recalled = None;
                self.save_config(ctx);
                self.view.note = Some(format!(
                    "{}: {n} presets read, the {} slots replaced",
                    path.display(),
                    presets::SLOTS
                ));
            }
        }
    }

    /// Replaces the project (PRD 9.11): the manual servers go, with their connections, and the
    /// project's come in; the discovered servers stay and take the settings the project has for
    /// them. The settings of this machine are not touched.
    fn open_project(&mut self, ctx: &egui::Context, project: Project) {
        let manual: Vec<ServerId> = self
            .state
            .servers
            .iter()
            .filter(|e| e.server.origin == Origin::Manual)
            .map(|e| e.server.id)
            .collect();
        for id in manual {
            let _ = self
                .backend
                .commands
                .send(Command::Disconnect { server_id: id });
            self.state.remove(id);
            if self.state.selected == Some(id) {
                self.state.selected = None;
                self.view.selected_path = None;
            }
        }
        let ports_before = self.config.osc_ports.clone();
        project.apply(&mut self.config);
        self.history = ManualHistory::from_entries(
            self.config
                .manual_entries
                .iter()
                .filter_map(|s| ManualEntry::parse(s).ok()),
        );
        self.config.manual_entries = self.history.entries().map(ToString::to_string).collect();
        let entries: Vec<ManualEntry> = self.history.entries().cloned().collect();
        for e in entries.iter().rev() {
            self.state.add_manual(e.to_server());
        }
        // A discovered server whose OSC port the project sets otherwise sends to the new one.
        for e in &self.state.servers {
            let key = e.key();
            let port = self.config.osc_ports.get(&key).copied();
            if e.server.origin != Origin::Manual && port != ports_before.get(&key).copied() {
                let _ = self.backend.commands.send(Command::SetOscPort {
                    server_id: e.server.id,
                    port,
                });
            }
        }
        self.view.preset_recalled = None;
        self.view.map_generation += 1;
        self.save_config(ctx);
    }

    /// Adds the servers of a list as manual entries, those not already listed, as many as the
    /// list holds; says what was done.
    fn import_servers(
        &mut self,
        ctx: &egui::Context,
        entries: Vec<ManualEntry>,
        skipped: usize,
    ) -> String {
        let (mut added, mut listed, mut over) = (0, 0, 0);
        for e in entries {
            let key = e.to_string();
            if self
                .state
                .servers
                .iter()
                .any(|s| s.key().eq_ignore_ascii_case(&key))
            {
                listed += 1;
                continue;
            }
            if self.history.len() >= oscq_discovery::HISTORY_LEN {
                over += 1;
                continue;
            }
            self.history.remember(e.clone());
            self.state.add_manual(e.to_server());
            added += 1;
        }
        if added > 0 {
            self.config.manual_entries = self.history.entries().map(ToString::to_string).collect();
            self.save_config(ctx);
        }
        let mut said = format!("{added} servers added");
        if listed > 0 {
            said.push_str(&format!(", {listed} already listed"));
        }
        if over > 0 {
            said.push_str(&format!(
                ", {over} not added, the list holds {}",
                oscq_discovery::HISTORY_LEN
            ));
        }
        if skipped > 0 {
            said.push_str(&format!(
                ", {skipped} skipped, OSC only or not a host and port"
            ));
        }
        said
    }

    /// The File menu (PRD 9.11), beside Theme and About. On macOS the application's menu bar
    /// carries it instead, once it is installed there.
    fn file_menu(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        #[cfg(target_os = "macos")]
        if self.view.menu_installed {
            return;
        }
        let selected = self.state.selected_entry();
        let enabled = |job: FileJob| {
            !self.view.file_busy
                && match job {
                    FileJob::ExportServers => !self.state.servers.is_empty(),
                    FileJob::ExportDocument => selected.is_some_and(|e| e.tree.is_some()),
                    FileJob::ExportTraffic => selected.is_some_and(|e| !e.traffic.is_empty()),
                    FileJob::ExportPresets => !self.config.presets.is_empty(),
                    _ => true,
                }
        };
        let shortcut = |key| {
            ui.ctx()
                .format_shortcut(&egui::KeyboardShortcut::new(Modifiers::COMMAND, key))
        };
        let (save_keys, open_keys) = (shortcut(Key::S), shortcut(Key::O));
        ui.menu_button(style::caps("File"), |ui| {
            file_item(ui, FileJob::SaveProject, enabled, Some(&save_keys), actions);
            file_item(ui, FileJob::OpenProject, enabled, Some(&open_keys), actions);
            ui.separator();
            ui.menu_button("Export", |ui| {
                for job in [
                    FileJob::ExportServers,
                    FileJob::ExportDocument,
                    FileJob::ExportTraffic,
                    FileJob::ExportPresets,
                ] {
                    file_item(ui, job, enabled, None, actions);
                }
            });
            ui.menu_button("Import", |ui| {
                for job in [FileJob::ImportServers, FileJob::ImportPresets] {
                    file_item(ui, job, enabled, None, actions);
                }
            });
        });
    }

    // ---------------------------------------------------------------- server pane

    fn server_pane(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        // As wide as the pane, whatever it holds: see `work_pane`.
        ui.set_min_width(ui.available_width());
        // The footer first, so the list above takes what remains.
        egui::Panel::bottom("server_footer")
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.add_space(GRID);
                // Wrapped, so About stays on screen in the narrowest pane.
                ui.horizontal_wrapped(|ui| {
                    let mut theme = self.config.theme;
                    egui::ComboBox::from_id_salt("theme")
                        .width(24.0 * GRID)
                        .selected_text(style::caps(match theme {
                            Theme::System => "Theme: system",
                            Theme::Dark => "Theme: dark",
                            Theme::Light => "Theme: light",
                        }))
                        .show_ui(ui, |ui| {
                            for (value, label) in [
                                (Theme::System, "System"),
                                (Theme::Dark, "Dark"),
                                (Theme::Light, "Light"),
                            ] {
                                ui.selectable_value(&mut theme, value, style::caps(label));
                            }
                        });
                    if theme != self.config.theme {
                        self.config.theme = theme;
                        apply_theme(ui.ctx(), theme);
                        self.save_config(ui.ctx());
                    }
                    if ui.button(style::caps("About")).clicked() {
                        request_about(ui.ctx());
                    }
                    self.file_menu(ui, actions);
                });
                ui.add_space(GRID);
            });
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(GRID);
                let (manual, discovered): (Vec<&ServerEntry>, Vec<&ServerEntry>) = self
                    .state
                    .servers
                    .iter()
                    .partition(|e| e.server.origin == Origin::Manual);
                style::section(ui, "Discovered");
                if discovered.is_empty() {
                    match &self.state.local_network {
                        // The system is refusing, or has not decided: nothing has been asked of
                        // the network, so nothing may be said about what is on it (CLAUDE.md
                        // law 1). What is said instead is where to allow it.
                        crate::state::LocalNetwork::Refused(reason) => {
                            ui.colored_label(
                                style::SIGNAL,
                                "Waiting for permission to search the network.",
                            )
                            .on_hover_text(format!("The system refused to send a query: {reason}"));
                            ui.weak(WHERE_TO_ALLOW);
                        }
                        // Discovery has not answered yet, or has sent its first query: in both
                        // nothing has come back, and there is nothing to say but that.
                        crate::state::LocalNetwork::Unknown | crate::state::LocalNetwork::Asked => {
                            ui.weak("Searching the network");
                        }
                        // Queries are going out and nothing has answered. The system taking a
                        // query is not the network receiving it, so this is not "none found":
                        // it says what was done and what came back, and where to look if a
                        // server is running (PITFALLS.md, 2026-11-18).
                        crate::state::LocalNetwork::Unanswered => {
                            // A time, not a running count: a count would repaint the window
                            // every second while it is at rest.
                            ui.weak(format!(
                                "Searching since {}. Nothing has answered.",
                                self.searching_since
                            ));
                            ui.weak(WHERE_TO_CHECK);
                            ui.weak("Use + manual for a host the network does not show.");
                        }
                        // The network has answered before, so an empty list is a fact about it.
                        crate::state::LocalNetwork::Heard => {
                            ui.weak(format!(
                                "Searching since {}, none found. Use + manual for a host the \
                                 network does not show.",
                                self.searching_since
                            ));
                        }
                    }
                }
                for e in &discovered {
                    server_row(ui, e, self.state.selected, actions);
                }
                let stale = discovered.iter().filter(|e| forgettable(e)).count();
                if stale > 0
                    && ui
                        .button(style::caps("Clear stale"))
                        .on_hover_text(format!(
                            "Remove the {stale} servers no longer advertised; one that is \
                             advertised again comes back"
                        ))
                        .clicked()
                {
                    actions.push(Action::ForgetAllStale);
                }
                ui.add_space(GROUP_GAP);
                style::section(ui, "Manual");
                for e in manual {
                    server_row(ui, e, self.state.selected, actions);
                }
                if ui.button(style::caps("+ manual")).clicked() {
                    self.view.manual_open = true;
                    self.view.manual_error = None;
                }
                if let Some(e) = self.state.selected_entry() {
                    if e.conn == ConnState::Connected
                        && ui.button(style::caps("Disconnect")).clicked()
                    {
                        actions.push(Action::Disconnect(e.server.id));
                    }
                    ui.add_space(GROUP_GAP);
                    style::section(ui, "OSC destination");
                    match &e.destination {
                        Some(Ok(d)) => {
                            let transport = match d.transport {
                                oscq_core::OscTransport::Udp => "UDP",
                                oscq_core::OscTransport::Tcp => "TCP",
                            };
                            ui.label(style::data(format!("{}:{} {transport}", d.host, d.port)));
                            ui.weak(port_source_text(d.port_source));
                            if d.port_source != PortSource::Advertised {
                                osc_port_editor(ui, e.server.id, d, &mut self.view, actions);
                            }
                        }
                        Some(Err(blocked)) => {
                            ui.colored_label(
                                ui.visuals().warn_fg_color,
                                format!("{CANNOT_SEND}: {blocked}"),
                            );
                        }
                        None => {
                            ui.weak("not known yet");
                        }
                    }
                }
            });
    }

    /// The working surface, whatever the tab: the pinned nodes, then the presets.
    fn work_pane(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        // A side pane is drawn as wide as its content: without this, a pane holding little
        // would be painted narrower than it was dragged, the rest of the window left blank, then
        // spring back on release.
        ui.set_min_width(ui.available_width());
        ui.add_space(GRID);
        style::section(ui, "Pinned");
        let entry = self.state.selected_entry();
        let pins: Vec<String> = entry
            .and_then(|e| self.config.pinned_paths.get(&e.key()))
            .cloned()
            .unwrap_or_default();
        match entry {
            None => {
                ui.weak("Select a server.");
            }
            Some(_) if pins.is_empty() => {
                ui.weak("Right click a node in the tree to pin it here.");
            }
            Some(e) => {
                // What the preset section takes below, open or folded to its header.
                let presets = if self.config.presets_open {
                    // The header, four rows of square slots, the gaps between them and the line
                    // of gestures under them, which wraps to two lines in a narrow pane.
                    76.0 * GRID
                } else {
                    8.0 * GRID
                };
                let height = (ui.available_height() - presets).max(4.0 * ROW_H);
                egui::ScrollArea::vertical()
                    .id_salt("pinned")
                    .max_height(height)
                    .auto_shrink([false, true])
                    .show_rows(ui, ROW_H, pins.len(), |ui, range| {
                        for path in &pins[range] {
                            pinned_row(ui, e, path, &mut self.view, actions);
                        }
                    });
            }
        }
        ui.add_space(GROUP_GAP);
        // Folded until opened: open, the sixteen slots take four rows of four.
        let open = self.config.presets_open;
        let header = ui
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = GRID;
                let chevron = if open {
                    glyph::Icon::ChevronDown
                } else {
                    glyph::Icon::ChevronRight
                };
                let icon = glyph::button_sized(
                    ui,
                    chevron,
                    "presets_fold",
                    egui::vec2(3.0 * GRID, style::CONTROL_H),
                    false,
                );
                let colour = ui.visuals().weak_text_color();
                let label =
                    ui.add(egui::Button::new(style::caps("Presets").color(colour)).frame(false));
                icon.union(label)
            })
            .inner;
        if header
            .on_hover_text(if open {
                "Fold the preset slots"
            } else {
                "Show the sixteen preset slots"
            })
            .clicked()
        {
            self.config.presets_open = !open;
            self.save_config(ui.ctx());
        }
        if !open {
            return;
        }
        let scope = if pins.is_empty() {
            "every writable node"
        } else {
            "the pinned nodes"
        };
        self.preset_slots(ui, scope, actions);
    }

    /// The sixteen preset slots (PRD 9.9). A slot is a square carrying its number, four to a
    /// row, as the human chose on 2026-11-17; since his decision of 2026-11-19 a filled one
    /// carries under its number how many values it holds and the server it was captured on, and
    /// the gestures are those of Max's `preset` object:
    ///
    /// - a click recalls, and does nothing on a slot that holds nothing,
    /// - a shift click captures into any slot, replacing what it holds,
    /// - a shift and option click empties one (option is alt away from macOS).
    ///
    /// No gesture asks for a confirmation. The line under the grid names all three and the scope
    /// a capture would take, so none of them has to be discovered; the right click menu names
    /// them in words as well, for a pointer that cannot hold a modifier. While a modifier is
    /// held, the slot under the pointer shows what the click would do in place of its number:
    /// the capture glyph, or the close glyph on a slot that would be emptied.
    fn preset_slots(&mut self, ui: &mut egui::Ui, scope: &str, actions: &mut Vec<Action>) {
        const SIDE: f32 = 12.0 * GRID;
        let p = style::palette(ui.visuals());
        let (bg, surface, ink, border, dim, label) =
            (p.bg, p.surface, p.text, p.border, p.dim, p.label);
        let cols = (((ui.available_width() + GRID) / (SIDE + GRID)).floor() as usize).clamp(1, 4);
        let (shift, alt) = ui.input(|i| (i.modifiers.shift, i.modifiers.alt));
        let mut capture = None;
        let mut recall = None;
        let mut clear = None;
        let mut nothing_to_recall = None;
        for row in 0..presets::SLOTS.div_ceil(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = GRID;
                for col in 0..cols {
                    let slot = row * cols + col + 1;
                    if slot > presets::SLOTS {
                        break;
                    }
                    let held = self.config.presets.get(&slot);
                    let (held_count, held_server) = match held {
                        Some(pre) => (Some(pre.values.len()), Some(pre.server_name.clone())),
                        None => (None, None),
                    };
                    let last = self.view.preset_recalled == Some(slot);
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(SIDE, SIDE), egui::Sense::hover());
                    let id = ui.id().with(("preset", slot));
                    let response = ui.interact(rect, id, egui::Sense::click());
                    let hovered = response.hovered();
                    if ui.is_rect_visible(rect) {
                        // Inverted when it was the last recalled, bordered when it holds
                        // values, dim when it is empty.
                        let (ground, edge, text) = match (held_count.is_some(), last) {
                            (true, true) => (ink, ink, bg),
                            (true, false) => (surface, ink, ink),
                            (false, _) => (bg, border, dim),
                        };
                        let ground = if hovered && !last {
                            style::palette(ui.visuals()).muted
                        } else {
                            ground
                        };
                        ui.painter().rect(
                            rect,
                            0.0,
                            ground,
                            egui::Stroke::new(style::HAIRLINE, edge),
                            egui::StrokeKind::Inside,
                        );
                        // What the click under this pointer would do, while the modifier is
                        // held: a glyph is drawn to the square it is given and cannot overflow
                        // it, whatever the width, which the word CAPTURE did, 56 points of text
                        // in a 40 point square (the human's decision of 2026-11-17).
                        let doing = match (hovered && shift, alt, held_count.is_some()) {
                            (true, true, true) => Some(glyph::Icon::Close),
                            (true, true, false) => None,
                            (true, false, _) => Some(glyph::Icon::Capture),
                            (false, _, _) => None,
                        };
                        match (doing, held_count, &held_server) {
                            (Some(icon), _, _) => glyph::paint(
                                ui.painter(),
                                egui::Rect::from_center_size(
                                    rect.center(),
                                    egui::Vec2::splat(glyph::SIZE),
                                ),
                                icon,
                                text,
                            ),
                            // A filled slot says how many values it holds and where they came
                            // from, so one is told from another without the pointer.
                            (None, Some(n), Some(name)) => {
                                Self::slot_number(
                                    ui,
                                    rect.center() - egui::vec2(0.0, 3.0 * GRID),
                                    slot,
                                    text,
                                );
                                Self::slot_small(
                                    ui,
                                    rect.center(),
                                    &n.to_string(),
                                    SIDE - GRID,
                                    egui::FontFamily::Monospace,
                                    text,
                                );
                                Self::slot_small(
                                    ui,
                                    rect.center() + egui::vec2(0.0, 3.0 * GRID),
                                    name,
                                    SIDE - GRID,
                                    egui::FontFamily::Proportional,
                                    if last { bg } else { label },
                                );
                            }
                            (None, _, _) => Self::slot_number(ui, rect.center(), slot, text),
                        }
                    }
                    if response.clicked() {
                        match (shift, alt, held_count.is_some()) {
                            (true, true, true) => clear = Some(slot),
                            (true, true, false) => {}
                            (true, false, _) => capture = Some(slot),
                            (false, _, true) => recall = Some(slot),
                            // A click on a slot holding nothing has nothing to recall. It
                            // captured here until 2026-11-19, which made one gesture mean two
                            // things; it now says what to press instead.
                            (false, _, false) => nothing_to_recall = Some(slot),
                        }
                    }
                    let menu_capture = &mut capture;
                    let menu_recall = &mut recall;
                    let menu_clear = &mut clear;
                    let hover = response.clone();
                    response.context_menu(|ui| {
                        if ui
                            .add_enabled(
                                held_count.is_some(),
                                egui::Button::new("Recall").frame(false),
                            )
                            .clicked()
                        {
                            *menu_recall = Some(slot);
                            ui.close();
                        }
                        if ui.add(egui::Button::new("Capture").frame(false)).clicked() {
                            *menu_capture = Some(slot);
                            ui.close();
                        }
                        if ui
                            .add_enabled(
                                held_count.is_some(),
                                egui::Button::new("Clear").frame(false),
                            )
                            .clicked()
                        {
                            *menu_clear = Some(slot);
                            ui.close();
                        }
                    });
                    // Hover texts are built only when shown: a frame builds none.
                    hover.on_hover_ui(|ui| match (held_count, &held_server) {
                        (Some(n), Some(name)) => {
                            ui.label(format!("Slot {slot:02}: {n} values, captured on {name}"));
                            ui.label("Click to send them to this server.");
                        }
                        _ => {
                            ui.label(format!("Slot {slot:02}: empty"));
                            ui.label(format!("Shift click to store {scope} of this server."));
                        }
                    });
                }
            });
        }
        ui.add_space(GRID);
        // The three gestures and the scope, so that none of them has to be found by trying.
        let option = if cfg!(target_os = "macos") {
            "option"
        } else {
            "alt"
        };
        ui.label(
            RichText::new(format!(
                "Click recalls. Shift click captures {scope}. Shift {option} click clears."
            ))
            .size(style::SMALL)
            .color(label),
        );
        if let Some(slot) = capture {
            actions.push(Action::Capture(slot));
        }
        if let Some(slot) = recall {
            actions.push(Action::Recall(slot));
        }
        if let Some(slot) = clear {
            actions.push(Action::ClearSlot(slot));
        }
        if let Some(slot) = nothing_to_recall {
            self.view.note = Some(format!(
                "Slot {slot:02} is empty: shift click to capture into it"
            ));
        }
    }

    /// A slot's number, centred on `at`.
    fn slot_number(ui: &egui::Ui, at: egui::Pos2, slot: usize, colour: Color32) {
        let galley = ui.ctx().fonts_mut(|f| {
            f.layout_no_wrap(
                format!("{slot:02}"),
                egui::FontId::new(style::DATA, egui::FontFamily::Monospace),
                colour,
            )
        });
        ui.painter()
            .galley(at - galley.size() * 0.5, galley, colour);
    }

    /// A line inside a slot, under its number, cut to `width` so that nothing a slot draws ever
    /// leaves its own square whatever the server is called.
    fn slot_small(
        ui: &egui::Ui,
        at: egui::Pos2,
        text: &str,
        width: f32,
        family: egui::FontFamily,
        colour: Color32,
    ) {
        let galley = ui.ctx().fonts_mut(|f| {
            let mut job = egui::text::LayoutJob::single_section(
                text.to_owned(),
                egui::TextFormat {
                    font_id: egui::FontId::new(style::SLOT_LINE, family),
                    color: colour,
                    ..Default::default()
                },
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(width);
            f.layout_job(job)
        });
        ui.painter()
            .galley(at - galley.size() * 0.5, galley, colour);
    }

    fn manual_modal(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.view.manual_open {
            return;
        }
        let mut connect = None;
        let response = egui::Modal::new(egui::Id::new("manual")).show(ctx, |ui| {
            ui.heading("Connect to host:port");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.view.manual_text)
                    .hint_text("192.168.1.20:2345 or [fe80::1]:2345")
                    .desired_width(260.0),
            );
            edit.request_focus();
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if let Some(err) = &self.view.manual_error {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
            if !self.history.is_empty() {
                ui.label("Recent");
                for e in self.history.entries() {
                    if ui.button(e.to_string()).clicked() {
                        self.view.manual_text = e.to_string();
                    }
                }
            }
            ui.horizontal(|ui| {
                if ui.button("Connect").clicked() || enter {
                    connect = Some(self.view.manual_text.clone());
                }
                if ui.button("Cancel").clicked() {
                    self.view.manual_open = false;
                }
            });
        });
        if response.should_close() {
            self.view.manual_open = false;
        }
        if let Some(text) = connect {
            match ManualEntry::parse(&text) {
                Ok(entry) => {
                    self.history.remember(entry.clone());
                    self.config.manual_entries =
                        self.history.entries().map(ToString::to_string).collect();
                    let id = self.state.add_manual(entry.to_server());
                    self.view.manual_open = false;
                    self.view.manual_text.clear();
                    actions.push(Action::SelectServer(id));
                    actions.push(Action::Connect(id));
                }
                Err(e) => self.view.manual_error = Some(e.to_string()),
            }
        }
    }

    fn about_modal(&mut self, ctx: &egui::Context) {
        if !self.view.about_open {
            return;
        }
        let response = egui::Modal::new(egui::Id::new("about")).show(ctx, |ui| {
            for line in about_lines() {
                match line {
                    AboutLine::Title(t) => {
                        ui.heading(t);
                    }
                    AboutLine::Text(t) => {
                        ui.label(t);
                    }
                    AboutLine::Link(text, url) => {
                        ui.hyperlink_to(style::data(text), url);
                    }
                }
            }
            ui.add_space(style::ITEM_GAP);
            if ui.button(style::caps("Close")).clicked() {
                self.view.about_open = false;
            }
        });
        if response.should_close() {
            self.view.about_open = false;
        }
    }

    // ---------------------------------------------------------------- status bar

    /// PRD 9.6: a warning the window counts, it also names. An `InvalidAttribute` gives the
    /// attribute, the value the server sent for it, and that it counts as absent: the count alone
    /// says neither which attribute was dropped nor what it held, so nothing on screen told a user
    /// that a `WS_IP` of `""` was the reason a server was never followed live. The diagnostics of
    /// `HOST_INFO` come first, concerning the server itself rather than a node of its tree.
    fn warning_lines(e: &ServerEntry, tree: Option<&TreeState>) -> Vec<String> {
        fn absent(what: &str, key: &str, raw: Option<&serde_json::Value>) -> String {
            match raw {
                Some(v) => format!("{what} {key}: {v} treated as absent"),
                None => format!("{what} {key} treated as absent"),
            }
        }
        let mut lines = Vec::new();
        for d in &e.host_info_diagnostics {
            lines.push(match &d.kind {
                DiagnosticKind::InvalidAttribute(key) => absent(
                    "HOST_INFO",
                    key,
                    e.host_info.as_ref().and_then(|i| i.extra.get(key)),
                ),
                other => format!("HOST_INFO: {}", Self::warning_kind(other)),
            });
        }
        for d in tree.iter().flat_map(|t| t.diagnostics.iter()) {
            lines.push(match &d.kind {
                DiagnosticKind::InvalidAttribute(key) => absent(
                    &d.path,
                    key,
                    tree.and_then(|t| t.node(&d.path))
                        .and_then(|n| n.extra.get(key)),
                ),
                other => format!("{}: {}", d.path, Self::warning_kind(other)),
            });
        }
        lines
    }

    /// `1 warning`, `2 warnings`: a count the window writes in words a reader does not stumble
    /// on, rather than always in the plural.
    fn counted(n: usize, word: &str) -> String {
        if n == 1 {
            format!("1 {word}")
        } else {
            format!("{n} {word}s")
        }
    }

    /// Every other kind of diagnostic in its own words, so that a counted warning is never left
    /// without its line.
    fn warning_kind(kind: &DiagnosticKind) -> String {
        match kind {
            DiagnosticKind::MissingFullPath => {
                "FULL_PATH absent or not a string, derived from the parent".to_owned()
            }
            DiagnosticKind::InvalidOscPath(e) => {
                format!("FULL_PATH is not an OSC address: {e}. Nothing can be sent to it")
            }
            DiagnosticKind::InvalidType(e) => {
                format!("TYPE could not be read: {e}. Nothing can be sent to it")
            }
            DiagnosticKind::ValueLengthMismatch { declared, received } => {
                format!("TYPE declares {declared} values and VALUE carries {received}")
            }
            DiagnosticKind::InvalidAccess => {
                "ACCESS is not 0, 1, 2 or 3: treated as absent".to_owned()
            }
            DiagnosticKind::InvalidAttribute(key) => format!("{key} treated as absent"),
            DiagnosticKind::InvalidChild(name) => {
                format!("CONTENTS entry {name} is not an object: skipped")
            }
            DiagnosticKind::DepthLimit => "CONTENTS below the depth limit were dropped".to_owned(),
            DiagnosticKind::HostInfoIgnored => {
                "the HOST_INFO query was answered with an address space document".to_owned()
            }
        }
    }

    /// One line in fixed zones: state, server, transport, node count, then the message (PRD 9.1).
    /// Each zone is short; the details are on hover.
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let zone = |ui: &mut egui::Ui, width: f32, add: &mut dyn FnMut(&mut egui::Ui)| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, ROW_H),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_width(width);
                    add(ui);
                },
            );
        };
        ui.horizontal_centered(|ui| {
            // The zones are split by 1 px rules, each drawn down the middle of the gap that
            // separated two zones before: `style::divider` carries the gap, so the item spacing
            // is zero and the line of zones is exactly as wide as it was.
            ui.spacing_mut().item_spacing.x = 0.0;
            let Some(e) = self.state.selected_entry() else {
                ui.weak("No server selected");
                if let Some(n) = &self.view.note {
                    ui.add(egui::Label::new(RichText::new(n).weak()).truncate());
                }
                return;
            };
            // The message: the last error, or a failed reading of peers, or why nothing can be
            // sent, or a note. What it cuts short is whole on hover.
            let peers = peers_failures(&self.state, self.view.tab == Tab::Map);
            let message = error_text(e)
                .map(|t| (t, ui.visuals().error_fg_color))
                .or_else(|| match &e.conn {
                    ConnState::Failed(r) => Some((r.clone(), ui.visuals().error_fg_color)),
                    _ => None,
                })
                .or_else(|| {
                    let first = peers.first()?;
                    let text = match peers.len() {
                        1 => first.clone(),
                        n => format!("{first} (and {} more)", n - 1),
                    };
                    Some((text, ui.visuals().error_fg_color))
                })
                .or_else(|| {
                    e.send_blocked()
                        .filter(|_| e.conn == ConnState::Connected)
                        .map(|r| (format!("not controllable: {r}"), ui.visuals().warn_fg_color))
                })
                .or_else(|| match values_text(e) {
                    Some((t, true)) => Some((t, ui.visuals().warn_fg_color)),
                    _ => None,
                })
                .or_else(|| {
                    self.state
                        .global_error
                        .clone()
                        .map(|g| (g, ui.visuals().error_fg_color))
                })
                .or_else(|| {
                    self.view
                        .note
                        .clone()
                        .map(|n| (n, ui.visuals().weak_text_color()))
                });
            // The zones narrow together when the window does, the message keeping some room:
            // nothing runs past the edge of the window, the details stay on hover.
            let gaps = 4.0 * GROUP_GAP;
            let message_floor = if message.is_some() { 32.0 * GRID } else { 0.0 };
            let scale =
                ((ui.available_width() - gaps - message_floor) / (168.0 * GRID)).clamp(0.0, 1.0);
            let hidden = if self.config.hide_read_only {
                Some(hidden_paths(&mut self.view.hidden, e).len())
            } else {
                None
            };
            // The state: a dot in the signal colour when the connection is live or wants
            // attention, grey otherwise, and the state in words beside it (PRD 9.6).
            zone(ui, 36.0 * GRID * scale, &mut |ui| {
                ui.spacing_mut().item_spacing.x = GRID;
                status_dot(ui, dot_colour(ui.visuals(), e), !e.server.stale);
                ui.add(egui::Label::new(style::caps(state_text(e))).truncate())
                    .on_hover_ui(|ui| {
                        ui.label(conn_text(e));
                        if let Some((v, _)) = values_text(e) {
                            ui.label(v);
                        }
                    });
            });
            style::divider(ui, ROW_H);
            zone(ui, 40.0 * GRID * scale, &mut |ui| {
                ui.add(egui::Label::new(RichText::new(e.declared_name()).strong()).truncate())
                    .on_hover_ui(|ui| {
                        ui.label(server_tooltip(e));
                    });
            });
            style::divider(ui, ROW_H);
            zone(ui, 52.0 * GRID * scale, &mut |ui| {
                let text = match &e.destination {
                    Some(Ok(d)) => {
                        let transport = match d.transport {
                            oscq_core::OscTransport::Udp => "UDP",
                            oscq_core::OscTransport::Tcp => "TCP",
                        };
                        format!("OSC {}:{} {transport}", d.host, d.port)
                    }
                    Some(Err(_)) => "OSC: cannot send".to_owned(),
                    None => "OSC: not known yet".to_owned(),
                };
                ui.add(egui::Label::new(style::data(text)).truncate())
                    .on_hover_ui(|ui| match &e.destination {
                        Some(Ok(d)) => {
                            ui.label(port_source_text(d.port_source));
                            if e.host_info.as_ref().is_some_and(|h| h.query_ignored) {
                                ui.label(
                                    "HOST_INFO ignored by the server, defaults used: OSC and \
                                     WebSocket on the HTTP address and port",
                                );
                            }
                        }
                        Some(Err(blocked)) => {
                            ui.label(blocked.to_string());
                        }
                        None => {}
                    });
            });
            style::divider(ui, ROW_H);
            zone(ui, 40.0 * GRID * scale, &mut |ui| {
                let warnings = Self::warning_lines(e, e.tree.as_ref());
                // Hidden nodes are a count of the tree: without one, nothing is hidden.
                let hidden = hidden.filter(|_| e.tree.is_some());
                let mut text = String::new();
                if let Some(t) = &e.tree {
                    text = Self::counted(t.nodes.saturating_sub(1), "node");
                    if let Some(n) = hidden {
                        text.push_str(&format!(", {n} hidden"));
                    }
                }
                // A warning of the `HOST_INFO` stands on its own: it was read before any tree was
                // asked for, and a server whose tree never loads is where it matters most.
                if !warnings.is_empty() {
                    let counted = Self::counted(warnings.len(), "warning");
                    if text.is_empty() {
                        text = counted;
                    } else {
                        text.push_str(&format!(", {counted}"));
                    }
                }
                if !text.is_empty() {
                    let label = ui.add(egui::Label::new(text).truncate());
                    if hidden.is_some() || !warnings.is_empty() {
                        label.on_hover_ui(|ui| {
                            if let Some(n) = hidden {
                                ui.label(format!(
                                    "{} hidden: read only, or containers holding only read only \
                                     nodes. Unchecking Writable, in the toolbar, shows them again.",
                                    Self::counted(n, "node")
                                ));
                            }
                            // Each warning named, not just counted: PRD 9.6.
                            for line in &warnings {
                                ui.label(line);
                            }
                        });
                    }
                }
            });
            if let Some((text, colour)) = message {
                style::divider(ui, ROW_H);
                // The whole is given on hover below: egui's own tooltip of a cut label would
                // show it a second time.
                let label = ui.add(
                    egui::Label::new(RichText::new(&text).color(colour))
                        .truncate()
                        .show_tooltip_when_elided(false),
                );
                if peers.len() > 1 && text.starts_with(&peers[0]) {
                    label.on_hover_ui(|ui| {
                        for line in &peers {
                            ui.label(line);
                        }
                    });
                } else {
                    label.on_hover_text(text);
                }
            }
        });
    }

    // ---------------------------------------------------------------- main pane

    fn main_pane(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let Some(id) = self.state.selected else {
            ui.centered_and_justified(|ui| ui.weak("Select a server, or use + manual"));
            return;
        };
        ui.add_space(GRID);
        // The tabs and Refresh first, then the filter and the root fields sharing what the line
        // has left. The fields go to a line of their own only when that is less than their
        // least widths: on a wide window everything holds on one line; on a narrow one nothing
        // runs under the right pane.
        ui.horizontal_wrapped(|ui| {
            ui.set_min_height(ROW_H);
            let width = ui.available_width();
            // The four tabs are one segmented bar, allocated as one rectangle: the group never
            // breaks across two lines, and the line still holds at 1060 points.
            let gap = ui.spacing().item_spacing.x;
            style::segmented(
                ui,
                &mut self.view.tab,
                &[
                    (
                        Tab::Tree,
                        "Tree",
                        "The address space of the selected server",
                    ),
                    (
                        Tab::Json,
                        "JSON",
                        "The document exactly as the server sent it",
                    ),
                    (Tab::Traffic, "Traffic", "Every OSC message in and out"),
                    (
                        Tab::Map,
                        "Map",
                        "What the servers publish of their own connections",
                    ),
                ],
            );
            // Groups apart by GROUP_GAP, the item spacing included.
            ui.add_space(GROUP_GAP - gap);
            let on_map = self.view.tab == Tab::Map;
            if glyph::icon_button(ui, glyph::Icon::Refresh, "refresh")
                .on_hover_text(if on_map {
                    "Read the peers of every server again (F5)"
                } else {
                    "Refresh the selected node, or the whole tree, and the listeners (F5)"
                })
                .clicked()
            {
                if on_map {
                    actions.push(Action::ReadPeers(PeersScope::All));
                } else {
                    actions.push(self.refresh_action());
                    actions.push(Action::ReadPeers(PeersScope::Selected));
                }
            }
            ui.add_space(GROUP_GAP - gap);
            let mut hide = self.config.hide_read_only;
            if ui
                .checkbox(&mut hide, style::caps("Writable"))
                .on_hover_text(
                    "Hide the nodes that cannot be written, and the containers left with none",
                )
                .changed()
            {
                self.config.hide_read_only = hide;
                self.save_config(ui.ctx());
            }
            ui.add_space(GROUP_GAP - gap);
            let (filter_min, root_min) = (16.0 * GRID, 18.0 * GRID);
            // In a wrapping layout `available_width` is the whole line's: what is left of it is
            // from the cursor to the right edge.
            let mut room = ui.max_rect().right() - ui.cursor().min.x;
            if room < filter_min + gap + root_min + GRID {
                ui.end_row();
                room = width;
            }
            // Three parts to the filter, two to the root, each within its least and most width.
            // A grid step of slack: two fields filling the line exactly would wrap on rounding.
            // The root keeps its least width before the filter takes its three parts: the two
            // never ask for more than the line has, which would send the root alone to the next.
            let share = (room - gap - GRID).max(0.0).floor();
            let filter_w = (share * 0.6)
                .min(share - root_min)
                .clamp(filter_min.min(share), 64.0 * GRID);
            let root_w = (share - filter_w).clamp(root_min.min(share), 48.0 * GRID);
            let filter = ui.add(
                egui::TextEdit::singleline(&mut self.view.filter)
                    .id(egui::Id::new("filter"))
                    .font(egui::TextStyle::Monospace)
                    .hint_text("filter  /")
                    .desired_width(filter_w),
            );
            if std::mem::take(&mut self.view.focus_filter) {
                filter.request_focus();
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.view.prefix)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("root at path")
                    .desired_width(root_w),
            );
        });
        ui.add_space(style::ITEM_GAP);
        // The map shows every server, whatever the state of the selected one.
        if self.view.tab == Tab::Map {
            self.map_tab(ui, actions);
            return;
        }
        let Some(entry) = self.state.entry(id) else {
            return;
        };
        if entry.tree.is_none() {
            ui.label(conn_text(entry));
            if matches!(
                entry.conn,
                ConnState::Failed(_) | ConnState::Disconnected | ConnState::Idle
            ) && entry.server.kind.connectable()
                && ui.button("Retry").clicked()
            {
                actions.push(Action::Connect(id));
            }
            return;
        }
        match self.view.tab {
            Tab::Tree => {
                let pins = self
                    .config
                    .pinned_paths
                    .get(&entry.key())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                tree_tab(
                    ui,
                    entry,
                    pins,
                    self.config.hide_read_only,
                    &mut self.view,
                    actions,
                )
            }
            Tab::Json => json_tab(ui, entry, &mut self.view, &self.backend.io, actions),
            Tab::Traffic => {
                let started = self.started;
                if let Some(e) = self.state.entry_mut(id) {
                    traffic_tab(ui, e, &mut self.view, started);
                }
            }
            // Drawn above, before the selected server's tree is asked for.
            Tab::Map => {}
        }
    }

    /// The map tab (PRD 9.10): what the servers publish of their own connections, drawn. It
    /// reads; it connects nothing. Zoom and pan only: the places are computed.
    fn map_tab(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5)) {
            actions.push(Action::ReadPeers(PeersScope::All));
        }
        let interval = self.config.peers_poll();
        let model = map::build(&self.state, Instant::now(), interval, APP_NAME);
        ui.horizontal_wrapped(|ui| {
            ui.set_min_height(ROW_H);
            // PRD 7.6: the polling is said, and never presented as live.
            ui.weak(map_caption(interval));
            if ui
                .button("Fit")
                .on_hover_text(
                    "Show the whole map. Scroll to pan, pinch or Ctrl and scroll to zoom. \
                     Drag a node to move it; click it to light it with its neighbours.",
                )
                .clicked()
            {
                self.view.map_moved = false;
                self.view.map_fitted = None;
            }
            let held = !self.config.map_positions.is_empty() || !self.view.map_session.is_empty();
            if ui
                .add_enabled(held, egui::Button::new("Release"))
                .on_hover_text("Let go of every position set by hand: the map places them again.")
                .on_disabled_hover_text("No node has been moved by hand.")
                .clicked()
            {
                self.config.map_positions.clear();
                self.view.map_session.clear();
                self.view.map_generation += 1;
                self.view.map_moved = false;
                self.view.map_fitted = None;
                self.save_config(ui.ctx());
            }
        });
        if self.view.map_focus.is_some()
            && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.view.map_focus = None;
        }
        // Until the user moves the view, it follows the map as nodes come and go.
        let outer = ui.available_size_before_wrap();
        let painter = ui.painter().clone();
        let name_w = |text: &str| {
            painter
                .layout_no_wrap(
                    text.to_owned(),
                    egui::FontId::proportional(style::BODY),
                    Color32::WHITE,
                )
                .size()
                .x
        };
        let key = MapKey {
            nodes: model
                .nodes
                .iter()
                .map(|n| (n.key.clone(), n.title.clone()))
                .collect(),
            edges: model.edges.iter().map(|e| (e.from, e.to)).collect(),
            canvas: [outer.x.round() as i32, outer.y.round() as i32],
            generation: self.view.map_generation,
        };
        let (config, session) = (&self.config, &self.view.map_session);
        let pinned = |node: &str| {
            config
                .map_position(node)
                .or_else(|| session.get(node).copied())
        };
        if self.view.map_arranged.as_ref().map(|(k, _)| k) != Some(&key) {
            let arranged = map::arrange(&model, outer, &name_w, &pinned);
            self.view.map_arranged = Some((key, arranged));
        }
        let Some((_, arranged)) = &self.view.map_arranged else {
            return;
        };
        let places = map::places(&model, arranged, outer, &name_w, &pinned);
        let bounds = places.bounds();
        // Never under the scale at which a name is readable (decision of 2026-11-14): Fit shows
        // the whole map when it holds at that scale, else as much as does, the rest panned to.
        let zoom = egui::Rangef::new(map::NAMES_READABLE, 1.0);
        let fitted = fit_scene(bounds, outer, zoom);
        if !self.view.map_moved && self.view.map_fitted != Some(bounds) {
            self.view.map_fitted = Some(bounds);
            self.view.map_scene = Some(fitted);
        }
        let scene = self.view.map_scene.get_or_insert(fitted);
        let selected = self.state.selected;
        let focus = self.view.map_focus.clone();
        let mut gesture = map::Gesture::default();
        let response = egui::Scene::new()
            .zoom_range(zoom)
            .max_inner_size(bounds.size())
            .show(ui, scene, |ui| {
                ui.allocate_rect(bounds, egui::Sense::hover());
                gesture = map::draw(ui, &model, &places, selected, focus.as_deref());
            })
            .response;
        if response.changed() {
            self.view.map_moved = true;
        }
        self.map_gesture(ui.ctx(), &model, &places, gesture, actions);
    }

    /// What a gesture on the map does. A drag sets the node's position by hand, which wins over
    /// the placement, and moves that node alone; a position whose node outlives its connection
    /// is written to the config when the drag ends. A click lights the node, with its edges and
    /// its neighbours, a second click puts it out; on a server's node it also selects that
    /// server, as the list does. A double click on a server's node opens its tree, at its root.
    fn map_gesture(
        &mut self,
        ctx: &egui::Context,
        model: &map::Model,
        places: &map::Places,
        gesture: map::Gesture,
        actions: &mut Vec<Action>,
    ) {
        if let Some((i, delta)) = gesture.dragged
            && let (Some(node), Some(rect)) = (model.nodes.get(i), places.rects.get(i))
        {
            let frame = places.frame.max(egui::Vec2::splat(1.0));
            let at = (rect.center().to_vec2() + delta) / frame;
            if node.kept() {
                self.config.set_map_position(&node.key, at);
            } else {
                self.view.map_session.insert(node.key.clone(), at);
            }
            // The view stays where the hand put it, rather than follow the map's new extent.
            self.view.map_moved = true;
        }
        if let Some(i) = gesture.released
            && model.nodes.get(i).is_some_and(map::Node::kept)
        {
            self.save_config(ctx);
        }
        if let Some(i) = gesture.clicked
            && let Some(node) = model.nodes.get(i)
        {
            self.view.map_focus = if self.view.map_focus.as_deref() == Some(node.key.as_str()) {
                None
            } else {
                Some(node.key.clone())
            };
            if let map::NodeKind::Server(id) = node.kind {
                actions.push(Action::SelectServer(id));
            }
        }
        if let Some(i) = gesture.double_clicked
            && let Some(map::NodeKind::Server(id)) = model.nodes.get(i).map(|n| n.kind)
        {
            actions.push(Action::SelectServer(id));
            self.view.tab = Tab::Tree;
            self.view.prefix.clear();
        }
    }

    fn refresh_action(&self) -> Action {
        let entry = self.state.selected_entry();
        let node = entry
            .and_then(|e| e.tree.as_ref())
            .zip(self.view.selected_path.as_ref())
            .and_then(|(t, p)| t.root.find(p));
        match node {
            Some(n) if n.is_container() => Action::RefreshTree(n.full_path.clone()),
            Some(n) => Action::RefreshValue(n.full_path.clone()),
            None => Action::RefreshTree("/".to_owned()),
        }
    }
}

impl eframe::App for InspectorApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // What the frame before this one cost the CPU, the window's own pass and its
        // rendering, as eframe measured it. Costs nothing when off.
        if let Some(seconds) = frame.info().cpu_usage {
            tracing::trace!(
                target: "oscq_inspector::frame_time",
                ms = f64::from(seconds) * 1000.0,
                "previous frame"
            );
        }
        self.frame(ui);
    }
}

/// The part of the map to show so that all of `bounds` is in view, in a pane of `outer` size:
/// the whole map, at the scale that holds it, never larger than life.
fn fit_scene(bounds: egui::Rect, outer: egui::Vec2, zoom: egui::Rangef) -> egui::Rect {
    let scale = map::fit_scale(bounds, outer);
    let scale = if scale.is_finite() {
        zoom.clamp(scale)
    } else {
        zoom.max
    };
    egui::Rect::from_center_size(bounds.center(), outer / scale)
}

/// What the map says of itself above its nodes: how it is read, and that it is not live.
fn map_caption(interval: Duration) -> String {
    format!(
        "Peers as each server publishes them, read every {} while this tab is shown: not live.",
        seconds_text(interval)
    )
}

/// A duration in seconds, as short as it is exact: "2 s", "0.25 s".
fn seconds_text(d: Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{} s", ms as f64 / 1000.0)
    }
}

impl Drop for InspectorApp {
    fn drop(&mut self) {
        let _ = self.backend.commands.send(Command::Shutdown);
        if let Some(mut owned) = self.owned.take() {
            use oscq_discovery::Discovery;
            owned.discovery.stop();
            owned.runtime.shutdown_background();
        }
    }
}

/// The kinds of the raw input events of this frame, `PointerMoved` and so on, for the frame trace.
fn input_kinds(ctx: &egui::Context) -> Vec<String> {
    ctx.input(|i| {
        i.raw
            .events
            .iter()
            .map(|e| {
                let d = format!("{e:?}");
                d.split(['(', ' ', '{'])
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    })
}

/// The variant of an event, for the trace that tells what keeps waking the window.
fn event_kind(e: &Event) -> &'static str {
    match e {
        Event::LocalNetwork { .. } => "LocalNetwork",
        Event::ServerFound(_) => "ServerFound",
        Event::ServerChanged(_) => "ServerChanged",
        Event::ServerStale(_) => "ServerStale",
        Event::HostInfo { .. } => "HostInfo",
        Event::HostInfoUnavailable { .. } => "HostInfoUnavailable",
        Event::TreeLoaded { .. } => "TreeLoaded",
        Event::SubtreeLoaded { .. } => "SubtreeLoaded",
        Event::ValueChanged { .. } => "ValueChanged",
        Event::PathAdded { .. } => "PathAdded",
        Event::PathRemoved { .. } => "PathRemoved",
        Event::PathRenamed { .. } => "PathRenamed",
        Event::TransportState { .. } => "TransportState",
        Event::TrafficLogged(_) => "TrafficLogged",
        Event::Peers { .. } => "Peers",
        Event::Error { .. } => "Error",
        Event::Succeeded { .. } => "Succeeded",
    }
}

/// Where the OSC port comes from, as the status bar says it.
fn port_source_text(source: PortSource) -> &'static str {
    match source {
        PortSource::Advertised => "port advertised",
        PortSource::InferredFromHttp => "port inferred from the HTTP port",
        PortSource::User => "port set by the user",
    }
}

/// The field to set the OSC port of a server that does not advertise one, and the button that
/// infers it again once set.
fn osc_port_editor(
    ui: &mut egui::Ui,
    id: ServerId,
    d: &oscq_core::OscDestination,
    view: &mut View,
    actions: &mut Vec<Action>,
) {
    if view.osc_port_shown != Some((id, d.port)) {
        view.osc_port_shown = Some((id, d.port));
        view.osc_port_text = d.port.to_string();
    }
    let field = ui
        .add(egui::TextEdit::singleline(&mut view.osc_port_text).desired_width(48.0))
        .on_hover_text(
            "The server does not advertise its OSC port. Set the port it receives OSC on; \
             it is kept for this server.",
        );
    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    if ui.small_button("Set OSC port").clicked() || enter {
        match view.osc_port_text.trim().parse::<u16>() {
            Ok(p) if p > 0 => actions.push(Action::SetOscPort(id, Some(p))),
            _ => view.note = Some(format!("not a port: {}", view.osc_port_text.trim())),
        }
    }
    if d.port_source == PortSource::User && ui.small_button("Infer OSC port").clicked() {
        actions.push(Action::SetOscPort(id, None));
    }
}

/// What a row or the status bar says of a writable node nothing can be sent to.
const CANNOT_SEND: &str = "cannot send";

/// The error the status bar shows for a server, with the path it concerns. A failed connection
/// is already told by the connection state, and is not said twice.
/// The failed readings of peers, each whole, as the status line gives them (PRD 9.6): the
/// selected server's first, then, on the map, which shows them all, every other server's, in
/// the order of the list, each named.
fn peers_failures(state: &AppState, all: bool) -> Vec<String> {
    let reason = |e: &ServerEntry| match e.peers_view() {
        PeersView::Failed(r) => Some(r.to_owned()),
        PeersView::Read {
            failure: Some(r), ..
        } => Some(r.to_owned()),
        _ => None,
    };
    let selected = state.selected_entry();
    let mut out: Vec<String> = selected
        .and_then(|e| reason(e).map(|r| format!("peers not read: {r}")))
        .into_iter()
        .collect();
    if all {
        out.extend(
            state
                .servers
                .iter()
                .filter(|e| Some(e.server.id) != selected.map(|s| s.server.id))
                .filter_map(|e| {
                    reason(e).map(|r| format!("peers of {} not read: {r}", e.declared_name()))
                }),
        );
    }
    out
}

fn error_text(e: &ServerEntry) -> Option<String> {
    let err = e.last_error.as_ref()?;
    if err.operation == oscq_core::Operation::Connect && matches!(e.conn, ConnState::Failed(_)) {
        return None;
    }
    Some(match &err.path {
        Some(p) => format!("{p}: {}", err.message),
        None => err.message.clone(),
    })
}

fn about_request_id() -> egui::Id {
    egui::Id::new("about_requested")
}

fn file_item(
    ui: &mut egui::Ui,
    job: FileJob,
    enabled: impl Fn(FileJob) -> bool,
    shortcut: Option<&str>,
    actions: &mut Vec<Action>,
) {
    let mut button = egui::Button::new(job.label());
    if let Some(keys) = shortcut {
        button = button.shortcut_text(keys);
    }
    if ui.add_enabled(enabled(job), button).clicked() {
        actions.push(Action::File(job));
        ui.close();
    }
}

/// A file job once its file is chosen, on a blocking thread of the runtime: the write, or the
/// read and its checks. Its failures are logged here, off the UI thread.
fn run_file_job(
    job: FileJob,
    path: PathBuf,
    contents: Vec<u8>,
    keep: Option<(Option<PathBuf>, Vec<u8>)>,
) -> FileDone {
    let done = if job.saves() {
        match config::write_atomic(&path, &contents) {
            Ok(()) => FileDone::Saved(path),
            Err(e) => FileDone::Failed(format!("Not saved to {}: {e}", path.display())),
        }
    } else {
        match project::read_limited(&path) {
            Ok(bytes) => read_file_job(job, path, &bytes, keep),
            Err(e) => FileDone::Failed(e),
        }
    };
    if let FileDone::Failed(reason) = &done {
        tracing::warn!(target: "oscq_inspector::failure", "{reason}");
    }
    done
}

fn read_file_job(
    job: FileJob,
    path: PathBuf,
    bytes: &[u8],
    keep: Option<(Option<PathBuf>, Vec<u8>)>,
) -> FileDone {
    let shown = path.display().to_string();
    match job {
        FileJob::OpenProject => match Project::parse(bytes) {
            Err(e) => FileDone::Failed(format!("{shown} not opened: {e}")),
            Ok(project) => {
                // The project replaced is kept first: if it cannot be, nothing is replaced.
                let kept = match keep {
                    Some((Some(dir), current)) => {
                        let at = dir.join(format!(
                            "autosave-{}.{}",
                            file_stamp(SystemTime::now(), true),
                            project::PROJECT_EXT
                        ));
                        if let Err(e) = config::write_atomic(&at, &current) {
                            return FileDone::Failed(format!(
                                "{shown} not opened: the current project could not be kept in \
                                 {}: {e}",
                                at.display()
                            ));
                        }
                        Some(at)
                    }
                    _ => None,
                };
                FileDone::Project {
                    project: Box::new(project),
                    path,
                    kept,
                }
            }
        },
        FileJob::ImportServers => match project::parse_servers(bytes) {
            Err(e) => FileDone::Failed(format!("{shown} not imported: {e}")),
            Ok((entries, skipped)) => FileDone::Servers {
                entries,
                skipped,
                path,
            },
        },
        FileJob::ImportPresets => match project::parse_presets(bytes) {
            Err(e) => FileDone::Failed(format!("{shown} not imported: {e}")),
            Ok(presets) => FileDone::Presets { presets, path },
        },
        _ => FileDone::Failed(format!("{shown}: nothing to read for {}", job.title())),
    }
}

/// The date and time in a file name: `2026-11-23-1032`, with the seconds when asked.
fn file_stamp(at: SystemTime, seconds: bool) -> String {
    let utc = time::OffsetDateTime::from(at);
    let t = match LOCAL_OFFSET.get() {
        Some(offset) => utc.to_offset(*offset),
        None => utc,
    };
    let mut out = format!(
        "{:04}-{:02}-{:02}-{:02}{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute()
    );
    if seconds {
        out.push_str(&format!("{:02}", t.second()));
    }
    out
}

/// A server's name as the start of a file name: what a file system takes everywhere, at most
/// 48 characters.
fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let stem = stem.trim().trim_matches('.').to_owned();
    if stem.is_empty() {
        "server".to_owned()
    } else {
        stem
    }
}

fn file_request_id() -> egui::Id {
    egui::Id::new("file_requested")
}

/// Runs an item of the File menu on the next frame of `ctx`. The macOS application menu calls
/// it, outside any frame.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn request_file(ctx: &egui::Context, job: FileJob) {
    ctx.data_mut(|d| d.insert_temp(file_request_id(), Some(job)));
    ctx.request_repaint();
}

/// Opens the about box on the next frame of `ctx`. The macOS application menu's About item calls
/// it, outside any frame.
pub fn request_about(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(about_request_id(), true));
    ctx.request_repaint();
}

/// What the about box says, from the manifest so it cannot drift from the release: the name, the
/// version, the author and his studio, the license when one is declared, the repository.
enum AboutLine {
    Title(&'static str),
    Text(String),
    Link(String, &'static str),
}

fn about_lines() -> Vec<AboutLine> {
    let mut lines = vec![
        AboutLine::Title(APP_NAME),
        AboutLine::Text(format!("version {}", env!("CARGO_PKG_VERSION"))),
        AboutLine::Text(format!("{}, Structure Void", env!("CARGO_PKG_AUTHORS"))),
    ];
    let license = env!("CARGO_PKG_LICENSE");
    if !license.is_empty() {
        lines.push(AboutLine::Text(format!("License {license}")));
    }
    let repository = env!("CARGO_PKG_REPOSITORY");
    lines.push(AboutLine::Link(
        repository.trim_start_matches("https://").to_owned(),
        repository,
    ));
    lines
}

/// The offset of local time from UTC, read once by `capture_local_offset`.
static LOCAL_OFFSET: std::sync::OnceLock<time::UtcOffset> = std::sync::OnceLock::new();

/// Reads the local time offset. On Linux and macOS the system gives it only to a process with a
/// single thread: call this first thing in `main`, before any thread starts.
pub fn capture_local_offset() {
    if let Ok(offset) = time::UtcOffset::current_local_offset() {
        let _ = LOCAL_OFFSET.set(offset);
    }
}

/// Hours, minutes and seconds of `at`, in local time, or in UTC, said so, when the local offset
/// is unknown.
fn clock_time_seconds(at: std::time::SystemTime) -> String {
    let utc = time::OffsetDateTime::from(at);
    match LOCAL_OFFSET.get() {
        Some(offset) => {
            let t = utc.to_offset(*offset);
            format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
        }
        None => format!(
            "{:02}:{:02}:{:02} UTC",
            utc.hour(),
            utc.minute(),
            utc.second()
        ),
    }
}

/// Hours and minutes of `at`, in local time, or in UTC, said so, when the local offset is unknown.
fn clock_time(at: std::time::SystemTime) -> String {
    let utc = time::OffsetDateTime::from(at);
    match LOCAL_OFFSET.get() {
        Some(offset) => {
            let t = utc.to_offset(*offset);
            format!("{:02}:{:02}", t.hour(), t.minute())
        }
        None => format!("{:02}:{:02} UTC", utc.hour(), utc.minute()),
    }
}

fn apply_theme(ctx: &egui::Context, theme: Theme) {
    ctx.set_theme(match theme {
        Theme::System => egui::ThemePreference::System,
        Theme::Dark => egui::ThemePreference::Dark,
        Theme::Light => egui::ThemePreference::Light,
    });
}

/// The colour of a server's state dot. One signal colour, and the greys of the palette: the
/// signal is for a connection that is live, and for one that wants attention; everything merely
/// observed is grey, brighter the further the connection has got. A dot never carries the state
/// alone: the word beside it says which of the two the signal means (PRD 9.6).
fn dot_colour(visuals: &egui::Visuals, e: &ServerEntry) -> Color32 {
    let p = style::palette(visuals);
    if e.server.kind == ServiceKind::OscOnly {
        return p.dim;
    }
    // Stale: last seen a while ago, and worth noticing.
    if e.server.stale {
        return style::SIGNAL;
    }
    // The greys climb with how far the connection has got, and the signal is kept for the two
    // states that want the eye: a socket that is pushing values, and a failure.
    match e.conn {
        ConnState::Idle | ConnState::Disconnected => p.dim,
        ConnState::Connecting => p.label,
        // Live: the server is pushing values of its own accord.
        ConnState::Connected if e.ws == WsState::Live => style::SIGNAL,
        // A socket that was up and dropped wants attention as a failure does.
        ConnState::Connected if matches!(e.ws, WsState::Lost { .. }) => style::SIGNAL,
        // Open and silent is not live (CLAUDE.md law 1), so it stays grey, the brightest grey:
        // the socket is up, and nothing has come down it yet.
        ConnState::Connected if e.ws == WsState::Open => p.text,
        // Connected over HTTP alone, values on refresh only.
        ConnState::Connected => p.body,
        ConnState::Failed(_) => style::SIGNAL,
    }
}

/// Where the values shown come from, as observed (PRD 9.6), and whether it is a warning. An open
/// WebSocket is not claimed live until the server has sent something on it.
fn values_text(e: &ServerEntry) -> Option<(String, bool)> {
    if e.conn != ConnState::Connected {
        return None;
    }
    Some(match &e.ws {
        WsState::Live => ("values live over the WebSocket".to_owned(), false),
        WsState::Open => (
            "WebSocket connected, no update received yet: values on refresh only".to_owned(),
            false,
        ),
        WsState::Absent => ("values on refresh only".to_owned(), false),
        WsState::Lost { retry_in, reason } => (
            format!(
                "values on refresh only: WebSocket lost ({reason}), retry in {:.1} s",
                retry_in.as_secs_f64()
            ),
            true,
        ),
    })
}

/// The connection state in a word or two, for the status bar; `conn_text` on hover.
fn state_text(e: &ServerEntry) -> &'static str {
    if e.server.stale {
        return "stale";
    }
    match &e.conn {
        ConnState::Idle => "discovered",
        ConnState::Connecting => "connecting",
        ConnState::Connected => match e.ws {
            WsState::Live => "live",
            WsState::Open => "connected, silent",
            WsState::Absent => "connected",
            WsState::Lost { .. } => "connected, socket lost",
        },
        ConnState::Failed(_) => "error",
        ConnState::Disconnected => "disconnected",
    }
}

/// A server in the list: its dot and name; a manual entry has its remove button, and so has a
/// discovered server no longer advertised (PRD 9.1). A discovered server still advertised has
/// none: it would come back with the next announcement.
fn server_row(
    ui: &mut egui::Ui,
    e: &ServerEntry,
    selected: Option<ServerId>,
    actions: &mut Vec<Action>,
) {
    ui.horizontal(|ui| {
        ui.set_min_height(ROW_H);
        ui.spacing_mut().item_spacing.x = GRID;
        status_dot(ui, dot_colour(ui.visuals(), e), !e.server.stale);
        // Its declared name, its address second, first on hover (CLAUDE.md law 2).
        let mut text = RichText::new(e.declared_name());
        if e.server.kind == ServiceKind::OscOnly || e.server.stale {
            text = text.weak();
        }
        let manual = e.server.origin == Origin::Manual;
        let forget = forgettable(e);
        // The remove button and the gap before it: reserved, or the panel grows every frame.
        let remove_w = if manual || forget { 8.0 * GRID } else { 0.0 };
        let name_w = (ui.available_width() - remove_w).max(10.0 * GRID);
        let label = if e.server.kind == ServiceKind::OscOnly {
            ui.add_enabled(
                false,
                egui::Button::selectable(false, text)
                    .right_text("")
                    .truncate()
                    .min_size(egui::vec2(name_w, style::CONTROL_H)),
            )
            .on_disabled_hover_text("OSC only, no query support")
        } else {
            ui.add(
                egui::Button::selectable(selected == Some(e.server.id), text)
                    .right_text("")
                    .truncate()
                    .min_size(egui::vec2(name_w, style::CONTROL_H)),
            )
        };
        if label
            .on_hover_ui(|ui| {
                ui.label(server_tooltip(e));
            })
            .clicked()
        {
            actions.push(Action::SelectServer(e.server.id));
        }
        // An icon since the visual refresh: no text to find, so a test reads its place back by
        // the `Id` `glyph::row_button` interacts with, under this row's own id.
        if manual
            && glyph::row_button(
                ui,
                glyph::Icon::Close,
                &format!("remove {}", e.key()),
                remove_w - GRID,
            )
            .on_hover_text("Remove this manual entry and its saved OSC port")
            .clicked()
        {
            actions.push(Action::RemoveManual(e.server.id));
        }
        if forget
            && glyph::row_button(
                ui,
                glyph::Icon::Close,
                &format!("forget {}", e.key()),
                remove_w - GRID,
            )
            .on_hover_text("Remove this server, no longer advertised; it comes back if it is again")
            .clicked()
        {
            actions.push(Action::ForgetStale(e.server.id));
        }
    });
}

/// A discovered server that may be removed from the list: no longer advertised, and not being
/// connected to.
fn forgettable(e: &ServerEntry) -> bool {
    e.server.origin != Origin::Manual && e.server.stale && e.conn != ConnState::Connecting
}

/// The server list as JSON: what the list shows, one object per server, in its order.
fn servers_json(servers: &[ServerEntry]) -> String {
    let list: Vec<serde_json::Value> = servers
        .iter()
        .map(|e| {
            let s = &e.server;
            serde_json::json!({
                "name": e.declared_name(),
                "advertised_name": s.name,
                "origin": if s.origin == Origin::Manual { "manual" } else { "discovered" },
                "kind": if s.kind == ServiceKind::OscOnly { "osc" } else { "oscquery" },
                "host": s.host,
                "port": s.port,
                "addresses": s.addresses.iter().map(|a| a.ip.to_string()).collect::<Vec<_>>(),
                "advertised": s.origin == Origin::Manual || !s.stale,
                "state": state_text(e),
            })
        })
        .collect();
    let mut out = serde_json::to_string_pretty(&serde_json::json!({
        "format": project::SERVERS_FORMAT,
        "version": project::VERSION,
        "servers": list,
    }))
    .unwrap_or_default();
    out.push('\n');
    out
}

/// A server's state dot: a square, since the system has no round corners (the human's decision
/// of 2026-11-17). It keeps the 10 point box the round dot had, so no row moves.
/// The square beside a server's name. `filled` says whether the state it stands for is a state
/// of this moment: a server no longer advertised is drawn hollow, in the same colour, because a
/// filled signal square means a server pushing values and the two must not read alike
/// (CLAUDE.md law 1).
fn status_dot(ui: &mut egui::Ui, colour: Color32, filled: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    let square = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(2.0 * GRID));
    if filled {
        ui.painter().rect_filled(square, 0.0, colour);
    } else {
        ui.painter().rect_stroke(
            square,
            0.0,
            egui::Stroke::new(style::HAIRLINE, colour),
            egui::StrokeKind::Inside,
        );
    }
}

fn conn_text(e: &ServerEntry) -> String {
    let mut s = match &e.conn {
        ConnState::Idle => "discovered".to_owned(),
        ConnState::Connecting => "connecting".to_owned(),
        ConnState::Connected => match e.ws {
            WsState::Live => "connected, WebSocket live".to_owned(),
            WsState::Open => "connected, WebSocket open, nothing received yet".to_owned(),
            WsState::Absent => "connected over HTTP".to_owned(),
            WsState::Lost { .. } => "connected over HTTP, WebSocket lost".to_owned(),
        },
        ConnState::Failed(r) => format!("error: {r}"),
        ConnState::Disconnected => "disconnected".to_owned(),
    };
    if e.server.stale {
        s.push_str(", stale: no longer advertised, select to retry");
    }
    s
}

fn server_tooltip(e: &ServerEntry) -> String {
    let mut t = format!("{}\n{}", e.key(), conn_text(e));
    for a in &e.server.addresses {
        let ifaces: Vec<String> = a
            .interfaces
            .iter()
            .map(|i| format!("{}#{}", i.name, i.index))
            .collect();
        t.push_str(&format!("\n{} {:?} {}", a.ip, a.class, ifaces.join(", ")));
    }
    t
}

// -------------------------------------------------------------------- tree tab

/// Full paths the tree hides when it shows writable nodes only: the methods that cannot be
/// written, and the containers whose children are all hidden. A container with no child known,
/// not loaded yet, stays: what it holds is not known to be read only.
fn read_only_paths(root: &oscq_core::model::Node, value_supported: bool) -> HashSet<String> {
    let mut hidden = HashSet::new();
    // Children before their parent, without recursion: the depth of a tree costs no stack.
    let mut stack = vec![(root, false)];
    while let Some((node, children_done)) = stack.pop() {
        if !children_done {
            stack.push((node, true));
            stack.extend(node.children().map(|c| (c, false)));
            continue;
        }
        let writable = node.is_method() && node.effective_access(value_supported).writable();
        let mut children = node.children().peekable();
        let hide = if children.peek().is_some() {
            !writable && children.all(|c| hidden.contains(&c.full_path))
        } else {
            node.is_method() && !writable
        };
        if hide && node.full_path != "/" {
            hidden.insert(node.full_path.clone());
        }
    }
    hidden
}

/// The names that hits carry in two containers or more: the hits that need their container shown
/// to be told apart. Hits of names found once, or in one container, show their name alone.
fn ambiguous_names(root: &oscq_core::model::Node, hits: &[Hit]) -> HashSet<String> {
    let mut parents: HashMap<&str, HashSet<&str>> = HashMap::new();
    for h in hits {
        if let Some(n) = tree::node_at(root, &h.index) {
            let (parent, name) = n.full_path.rsplit_once('/').unwrap_or(("", &n.full_path));
            parents.entry(name).or_default().insert(parent);
        }
    }
    parents
        .into_iter()
        .filter(|(_, p)| p.len() > 1)
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// The paths hidden in the tree of `entry`, computed once per tree.
fn hidden_paths<'a>(cache: &'a mut HiddenCache, entry: &ServerEntry) -> &'a HashSet<String> {
    let value_supported = entry.value_supported();
    match entry.tree.as_ref() {
        Some(t) => {
            let key = (entry.server.id, t.version, value_supported);
            if cache.key != Some(key) {
                cache.paths = read_only_paths(&t.root, value_supported);
                cache.key = Some(key);
            }
        }
        None => {
            cache.paths.clear();
            cache.key = None;
        }
    }
    &cache.paths
}

fn tree_tab(
    ui: &mut egui::Ui,
    entry: &ServerEntry,
    pinned: &[String],
    hide_read_only: bool,
    view: &mut View,
    actions: &mut Vec<Action>,
) {
    let Some(t) = entry.tree.as_ref() else {
        return;
    };
    let id = entry.server.id;
    let filtering = !view.filter.trim().is_empty();
    let empty = HashSet::new();
    let hidden = if hide_read_only {
        hidden_paths(&mut view.hidden, entry)
    } else {
        &empty
    };
    let shown = |index: &tree::NodeIndex| {
        tree::node_at(&t.root, index).is_some_and(|n| !hidden.contains(&n.full_path))
    };

    let rows: Vec<Row> = if filtering {
        let key = (id, t.version, view.filter.clone(), hide_read_only);
        if view.hits.key.as_ref() != Some(&key) {
            let mut hits = tree::fuzzy(&t.root, &view.filter);
            hits.retain(|h| shown(&h.index));
            view.hits.ambiguous = ambiguous_names(&t.root, &hits);
            view.hits.hits = hits;
            view.hits.key = Some(key);
        }
        view.hits
            .hits
            .iter()
            .map(|h| Row {
                index: h.index.clone(),
                depth: 0,
            })
            .collect()
    } else {
        let prefix = view.prefix.trim().to_owned();
        let key = (
            id,
            t.version,
            view.expanded_gen,
            prefix.clone(),
            hide_read_only,
        );
        if view.rows.key.as_ref() != Some(&key) {
            let base = if prefix.is_empty() {
                Vec::new()
            } else {
                tree::find(&t.root, &prefix)
                    .filter(|i| tree::node_at(&t.root, i).is_some_and(|n| n.is_container()))
                    .unwrap_or_default()
            };
            let mut rows = tree::visible_rows(&t.root, &base, &t.expanded);
            rows.retain(|r| shown(&r.index));
            view.rows.rows = rows;
            view.rows.key = Some(key);
        }
        if !prefix.is_empty()
            && tree::find(&t.root, &prefix)
                .and_then(|i| tree::node_at(&t.root, &i))
                .is_none_or(|n| !n.is_container())
        {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("no container at {prefix}, showing the whole tree"),
            );
        }
        view.rows.rows.clone()
    };

    keyboard(ui, t, &rows, view, actions);

    // The metadata column says what its listener badges mean on this server, or why it has
    // none (PRD 9.10): no badge is not the same thing on a server that publishes its peers
    // and on one that does not.
    let narrowed = view.tree_meta_w.is_some_and(|w| w < style::META_W);
    let header = listeners_header(entry, narrowed);
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 4.0 * GRID),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            // The scroll bar's place, so that the line ends where the column does.
            ui.add_space(ui.spacing().scroll.allocated_width());
            let colour = if header.warn {
                ui.visuals().warn_fg_color
            } else {
                ui.visuals().weak_text_color()
            };
            ui.add(egui::Label::new(RichText::new(&header.text).small().color(colour)).truncate())
                .on_hover_text(&header.hover);
        },
    );
    // Only a reading of a server that declares its peers gives badges.
    let listeners = match entry.peers_view() {
        PeersView::Read { snapshot, .. } => Some(snapshot),
        _ => None,
    };

    let row_h = ROW_H;
    let selected_pos = view.selected_path.as_ref().and_then(|p| {
        rows.iter()
            .position(|r| tree::node_at(&t.root, &r.index).is_some_and(|n| &n.full_path == p))
    });
    // Rows touch: the 24 px row holds its own margins.
    ui.spacing_mut().item_spacing.y = 0.0;
    let mut area = egui::ScrollArea::vertical().auto_shrink(false);
    if std::mem::take(&mut view.scroll_to_selected)
        && let Some(pos) = selected_pos
    {
        // Rows touch: the 24 px row holds its own margins.
        let target = (pos as f32 * row_h - ui.available_height() / 2.0).max(0.0);
        area = area.vertical_scroll_offset(target);
    }
    let send_blocked = entry.send_blocked();
    let value_supported = entry.value_supported();
    area.show_rows(ui, row_h, rows.len(), |ui, range| {
        // Measured inside the scroll area, whose bar takes part of the width.
        // The visible width: a ui can be wider than what shows of it.
        let visible = (ui.clip_rect().right() - ui.max_rect().left()).min(ui.available_width());
        let cols = Columns::tree(visible);
        view.tree_meta_w = Some(cols.meta);
        ui.spacing_mut().item_spacing.y = 0.0;
        for i in range {
            let row = &rows[i];
            let Some(node) = tree::node_at(&t.root, &row.index) else {
                continue;
            };
            let hit = if filtering {
                view.hits.hits.get(i).cloned()
            } else {
                None
            };
            if node.is_method() {
                view.visible_methods.push(node.full_path.clone());
            }
            let label: egui::WidgetText = match &hit {
                // The expander's place and the button's padding come off the name column.
                Some(h) => hit_label(
                    ui,
                    &node.full_path,
                    &h.positions,
                    cols.name - style::INDENT - 2.0 * ui.spacing().button_padding.x,
                    view.hits
                        .ambiguous
                        .contains(node.full_path.rsplit('/').next().unwrap_or_default()),
                )
                .into(),
                None => style::data(leaf_name(node)).into(),
            };
            let cell = NameCell {
                label,
                depth: row.depth,
                open: node
                    .is_container()
                    .then(|| t.expanded.contains(&node.full_path)),
                pinned: pinned.contains(&node.full_path),
                focusable: true,
            };
            node_row(
                ui,
                cols,
                entry,
                t,
                node,
                cell,
                send_blocked.as_deref(),
                value_supported,
                listeners,
                view,
                actions,
            );
        }
    });
}

/// What the tree's metadata column says of its listener badges.
struct ListenersHeader {
    text: String,
    hover: String,
    warn: bool,
}

/// PRD 9.10: the column says which it is, a server whose peers listen to nothing or a server
/// that does not publish its peers. A reading is dated by its time of day, not by its age: the
/// tree reads its listeners when the tab opens and on Refresh, and an age would go stale on a
/// window that does not repaint.
fn listeners_header(e: &ServerEntry, narrowed: bool) -> ListenersHeader {
    let plain = |text: &str, hover: &str| ListenersHeader {
        text: text.to_owned(),
        hover: hover.to_owned(),
        warn: false,
    };
    match e.peers_view() {
        PeersView::NotConnected => plain(
            "listeners: not known, not connected",
            "Who listens to the methods of this server was never read, and cannot be: it is \
             not connected.",
        ),
        PeersView::HostInfoUnknown => plain(
            "listeners: not known, HOST_INFO not read",
            "Whether this server publishes its peers is declared in its HOST_INFO, which could \
             not be read.",
        ),
        PeersView::NotPublished => plain(
            "listeners: not published by this server",
            "This server does not declare PEERS in its HOST_INFO: who listens to its methods \
             is not known. No count in this column means not published, not zero.",
        ),
        PeersView::NotRead => plain(
            "listeners: not read yet",
            "This server publishes its peers; they have not been read yet.",
        ),
        PeersView::Failed(reason) => ListenersHeader {
            text: format!(
                "listeners: not read, {}",
                crate::state::short_reason(reason)
            ),
            hover: format!(
                "This server declares PEERS in its HOST_INFO, and reading them failed: \
                 {reason}. Refresh reads them again."
            ),
            warn: true,
        },
        PeersView::Read { .. } if narrowed => plain(
            "listeners: not shown at this width",
            "The column is narrowed to the access flags: widen the pane to see who listens to \
             each method.",
        ),
        PeersView::Read { snapshot, failure } => {
            let at = clock_time_seconds(snapshot.wall);
            let mut text = format!("listeners as of {at}");
            if failure.is_some() {
                text.push_str(", not read since");
            }
            ListenersHeader {
                text,
                hover: format!(
                    "The peers of this server that listen to each method, as the server \
                     published them at {at}: their count in this column, their names on \
                     hover. No count: no peer listens to that method. This application is \
                     left out: it listens to every method on screen. Refresh reads them \
                     again.{}",
                    failure.map_or_else(String::new, |r| format!(" The last reading failed: {r}."))
                ),
                warn: failure.is_some(),
            }
        }
    }
}

/// The listener badge of a method (PRD 9.10): how many peers listen to exactly its full path,
/// their names on hover. Drawn only when there is one at least.
fn listener_badge(ui: &mut egui::Ui, snapshot: &PeersSnapshot, path: &str) {
    let count = snapshot.listeners(path).count();
    if count == 0 {
        return;
    }
    let text = count.to_string();
    let width = (text.len() as f32 * 2.0 * GRID + 2.0 * GRID).max(5.0 * GRID);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, 4.0 * GRID), egui::Sense::hover());
    // A listener count is a live fact about this method, so it carries the signal colour, on a
    // square ground as everything else is.
    ui.painter().rect_filled(rect, 0.0, style::SIGNAL);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        FontId::monospace(style::DATA),
        style::DARK.bg,
    );
    response.on_hover_ui(|ui| {
        ui.label(if count == 1 {
            "Listened to by 1 peer:".to_owned()
        } else {
            format!("Listened to by {count} peers:")
        });
        for c in snapshot.listeners(path) {
            ui.label(style::data(client_label(c)));
        }
    });
}

/// The three columns of a row: name, control, metadata (PRD 9.2), each a multiple of the grid.
#[derive(Debug, Clone, Copy)]
struct Columns {
    name: f32,
    control: f32,
    meta: f32,
}

impl Columns {
    fn snap(x: f32) -> f32 {
        (x / GRID).floor() * GRID
    }

    /// The tree: the name close to its control, the metadata at the right edge. On a narrow
    /// pane the name gives way first, down to NAME_FLOOR, then the metadata, down to the access
    /// flags alone, then the name again: the widget is the tool and keeps its width, the name
    /// gives its full path on hover.
    fn tree(width: f32) -> Self {
        let full_name = 40.0 * GRID;
        let control = style::CONTROL_W;
        if width >= full_name + control + style::META_W {
            let name = Self::snap((width * 0.3).clamp(full_name, 72.0 * GRID));
            let meta = style::META_W;
            return Columns {
                name,
                control: Self::snap(width - name - meta),
                meta,
            };
        }
        let meta = if width >= style::NAME_FLOOR + control + style::META_W {
            style::META_W
        } else {
            style::FLAGS_W
        };
        Columns {
            name: Self::snap((width - control - meta).max(0.0)),
            control,
            meta,
        }
    }

    /// The pinned panel, narrower: the name is the full path, the metadata only the flags.
    fn pinned(width: f32) -> Self {
        let meta = 10.0 * GRID;
        let name = Self::snap((width * 0.4).max(24.0 * GRID));
        let control = Self::snap((width - name - meta).max(24.0 * GRID));
        Columns {
            name,
            control,
            meta,
        }
    }
}

/// What the name column of a row holds.
struct NameCell {
    label: egui::WidgetText,
    depth: usize,
    /// `Some(open)` for a container, which gets its expander.
    open: Option<bool>,
    pinned: bool,
    /// The row may take the keyboard focus of the selection (the tree, not the pinned panel).
    focusable: bool,
}

/// A row of the tree or of the pinned panel: name, control, metadata, in three strict columns.
/// The control column starts on the same vertical line on every row; the widget carries the
/// value, a node without a widget shows its value there as text.
#[allow(clippy::too_many_arguments)]
fn node_row(
    ui: &mut egui::Ui,
    cols: Columns,
    entry: &ServerEntry,
    t: &crate::state::TreeState,
    node: &oscq_core::Node,
    cell: NameCell,
    send_blocked: Option<&str>,
    value_supported: bool,
    listeners: Option<&PeersSnapshot>,
    view: &mut View,
    actions: &mut Vec<Action>,
) {
    let (row, _) = ui.allocate_exact_size(
        egui::vec2(cols.name + cols.control + cols.meta, ROW_H),
        egui::Sense::hover(),
    );
    let name_rect = egui::Rect::from_min_size(row.min, egui::vec2(cols.name, ROW_H));
    let control_rect = egui::Rect::from_min_size(
        egui::pos2(name_rect.right(), row.top()),
        egui::vec2(cols.control, ROW_H),
    );
    let meta_rect = egui::Rect::from_min_size(
        egui::pos2(control_rect.right(), row.top()),
        egui::vec2(cols.meta, ROW_H),
    );
    let cell_ui =
        |rect: egui::Rect, align: egui::Layout| egui::UiBuilder::new().max_rect(rect).layout(align);
    let left = egui::Layout::left_to_right(egui::Align::Center);
    // Guides: one thin line per ancestor level, so the eye follows the hierarchy.
    let guide = ui.visuals().widgets.noninteractive.bg_stroke;
    for level in 0..cell.depth {
        let x = name_rect.left() + level as f32 * style::INDENT + style::INDENT / 2.0;
        ui.painter().vline(
            x.round() + 0.5,
            name_rect.y_range(),
            egui::Stroke::new(1.0, guide.color),
        );
    }
    let selected = view.selected_path.as_deref() == Some(node.full_path.as_str());
    // The selected row of the tree is not inverted, as a list's selected line is: it keeps its
    // text and takes the control surface with a 2 px bar of the brightest ink down its left
    // edge (the human's decision of 2026-11-17). A row is the width of three columns, and the
    // bar marks where it starts whatever the indentation of the name inside it.
    if selected && ui.is_rect_visible(row) {
        let p = style::palette(ui.visuals());
        ui.painter().rect_filled(row, 0.0, p.surface);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(row.min, egui::vec2(2.0, row.height())),
            0.0,
            p.text,
        );
    }
    // Each column is a child ui inside the row already allocated: none moves the row's cursor.
    {
        let ui = &mut ui.new_child(cell_ui(name_rect, left));
        ui.set_clip_rect(name_rect.intersect(ui.clip_rect()));
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(cell.depth as f32 * style::INDENT);
        match cell.open {
            Some(open) => {
                let icon = if open {
                    glyph::Icon::ChevronDown
                } else {
                    glyph::Icon::ChevronRight
                };
                if glyph::button_sized(
                    ui,
                    icon,
                    &format!("expand {}", node.full_path),
                    egui::vec2(style::INDENT, style::CONTROL_H),
                    false,
                )
                .on_hover_text(if open { "Collapse" } else { "Expand" })
                .clicked()
                {
                    actions.push(Action::Toggle(node.full_path.clone()));
                }
            }
            // The expander's place, so names of one level align; none in the pinned panel.
            None if cell.focusable => ui.add_space(style::INDENT),
            None => {}
        }
        // Frameless: the row's own ground and its left bar carry the selection, so the name
        // keeps its colour instead of inverting with it.
        let label = ui
            .add(
                egui::Button::new(cell.label)
                    .frame(false)
                    .right_text("")
                    .truncate()
                    .min_size(egui::vec2(ui.available_width(), style::CONTROL_H)),
            )
            .on_hover_text(&node.full_path);
        if label.clicked() {
            actions.push(Action::SelectPath(node.full_path.clone()));
        }
        label.context_menu(|ui| {
            if ui.button("Copy path").clicked() {
                actions.push(Action::Copy(node.full_path.clone()));
                ui.close();
            }
            if ui
                .button(if cell.pinned { "Unpin" } else { "Pin" })
                .clicked()
            {
                actions.push(Action::TogglePin(node.full_path.clone()));
                ui.close();
            }
        });
    }

    let access = node.effective_access(value_supported);
    let p = widget::present(node, access, send_blocked);
    let pending = t.pending.get(&node.full_path);
    let shown = shown_value(t, node, p.value);
    {
        let ui = &mut ui.new_child(cell_ui(control_rect, left));
        ui.set_clip_rect(control_rect.intersect(ui.clip_rect()));
        // A slider and its numeric field fill the column, whatever its width; numeric fields
        // have one width, so their right edges align from row to row.
        ui.spacing_mut().slider_width =
            (cols.control - 20.0 * GRID).clamp(12.0 * GRID, 64.0 * GRID);
        ui.spacing_mut().interact_size.x = 16.0 * GRID;
        if p.widget {
            if widget::choose(node) == WidgetKind::Raw
                && let Shown::Read(text) = &shown
            {
                ui.label(style::data(text.clone()));
            }
            let focus = cell.focusable && selected && std::mem::take(&mut view.focus_widget);
            let edit = edit_widget(ui, node, pending, view, focus);
            match &edit {
                Some((_, SendMode::Drag)) => {
                    view.drag_open.insert(node.full_path.clone());
                }
                Some((_, SendMode::Final)) => {
                    view.drag_open.remove(&node.full_path);
                }
                None => {}
            }
            if let Some((args, mode)) = edit
                && let (Some(path), Some(sig)) = (node.path.clone(), signature_of(node))
            {
                actions.push(Action::Send(
                    SendReq {
                        server_id: entry.server.id,
                        path,
                        signature: sig,
                        args,
                        readable: access.readable(),
                    },
                    mode,
                ));
            }
        } else {
            // No widget: the value is the control column's content.
            match &shown {
                Shown::Sent(text) => {
                    ui.label(style::data(text.clone()).italics().weak());
                }
                Shown::Unavailable => {
                    ui.weak("unavailable");
                }
                Shown::Read(text) => {
                    ui.label(style::data(text.clone()));
                }
                Shown::Nothing => {}
            }
            // The node keeps the access its server declares; what is said is that nothing can
            // be sent.
            if let Some(reason) = &p.blocked {
                ui.weak(CANNOT_SEND).on_hover_text(reason);
            }
        }
    }

    {
        let ui = &mut ui.new_child(cell_ui(
            meta_rect,
            egui::Layout::right_to_left(egui::Align::Center),
        ));
        ui.set_clip_rect(meta_rect.intersect(ui.clip_rect()));
        {
            ui.spacing_mut().item_spacing.x = style::ITEM_GAP;
            if node.is_method() {
                let flags = format!(
                    "{}{}",
                    if access.readable() { "r" } else { "" },
                    if access.writable() { "w" } else { "" }
                );
                ui.label(style::data(flags).weak());
                // Narrowed to the flags alone, the column holds nothing else. The badge is
                // a method's: a container is never listened to, and its children's listeners
                // are not its own.
                if cols.meta >= style::META_W
                    && let Some(snapshot) = listeners
                {
                    listener_badge(ui, snapshot, &node.full_path);
                }
                if cols.meta >= style::META_W
                    && let Some(tags) = &node.type_raw
                {
                    ui.add(egui::Label::new(style::data(tags).weak()).truncate());
                }
                if cols.meta >= style::META_W && matches!(shown, Shown::Sent(_)) {
                    ui.label(style::data("sent").italics().weak())
                        .on_hover_text(if p.value {
                            "Sent, not yet confirmed by the server"
                        } else {
                            "Sent, not confirmed: this node cannot be read"
                        });
                }
            }
        }
    }
}

/// A row of the pinned panel: its cells, then a button that unpins it.
fn pinned_row(
    ui: &mut egui::Ui,
    e: &ServerEntry,
    path: &str,
    view: &mut View,
    actions: &mut Vec<Action>,
) {
    // The row, then its unpin button at the right: unpinning needs no right click. The button
    // is an icon since the visual refresh, so it carries no text: tests find it by the `Id`
    // `glyph::row_button` interacts with, `("icon", "unpin <path>")` under the row's own id.
    let unpin_w = 6.0 * GRID;
    let row = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            pinned_cells(ui, e, path, ui.available_width() - unpin_w, view, actions);
            if glyph::row_button(ui, glyph::Icon::Close, &format!("unpin {path}"), unpin_w)
                .on_hover_text("Unpin")
                .clicked()
            {
                actions.push(Action::TogglePin(path.to_owned()));
            }
        })
        .response
        .rect;
    // Pinned items are told apart by a hairline, the one place in the working surface where a
    // rule does the work that space does elsewhere (the human's decision of 2026-11-17). It is
    // painted on the row's own bottom edge and takes no height of its own: the panel is a
    // virtualised list of rows exactly `ROW_H` tall, and a rule that allocated space would put
    // every row out of step with the scroll.
    let colour = style::palette(ui.visuals()).subtle;
    ui.painter().hline(
        row.x_range(),
        row.max.y - style::HAIRLINE * 0.5,
        egui::Stroke::new(style::HAIRLINE, colour),
    );
}

/// The cells of a pinned row: the node as the tree draws it, its full path for a name, or the
/// path marked absent when the server does not have it.
fn pinned_cells(
    ui: &mut egui::Ui,
    e: &ServerEntry,
    path: &str,
    width: f32,
    view: &mut View,
    actions: &mut Vec<Action>,
) {
    let cols = Columns::pinned(width);
    let node = e.tree.as_ref().and_then(|t| t.node(path).map(|n| (t, n)));
    match node {
        Some((t, node)) => {
            let cell = NameCell {
                label: style::data(path).into(),
                depth: 0,
                open: None,
                pinned: true,
                focusable: false,
            };
            node_row(
                ui,
                cols,
                e,
                t,
                node,
                cell,
                e.send_blocked().as_deref(),
                e.value_supported(),
                None,
                view,
                actions,
            );
        }
        None => {
            // The same columns as a present node: the path, then "absent" where a control goes.
            let (row, _) = ui.allocate_exact_size(
                egui::vec2(cols.name + cols.control + cols.meta, ROW_H),
                egui::Sense::hover(),
            );
            let left = egui::Layout::left_to_right(egui::Align::Center);
            let name_rect = egui::Rect::from_min_size(row.min, egui::vec2(cols.name, ROW_H));
            let control_rect = egui::Rect::from_min_size(
                egui::pos2(name_rect.right(), row.top()),
                egui::vec2(cols.control, ROW_H),
            );
            let ui_at = |ui: &mut egui::Ui, rect| {
                ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(left))
            };
            let label = ui_at(ui, name_rect)
                .add(
                    egui::Button::selectable(false, style::data(path).weak())
                        .right_text("")
                        .truncate()
                        .min_size(egui::vec2(cols.name, style::CONTROL_H)),
                )
                .on_hover_text(path);
            label.context_menu(|ui| {
                if ui.button("Unpin").clicked() {
                    actions.push(Action::TogglePin(path.to_owned()));
                    ui.close();
                }
            });
            ui_at(ui, control_rect)
                .weak("absent")
                .on_hover_text("Not in the tree of this server: not published, or not loaded yet");
        }
    }
}

/// What the value column of a row shows.
#[derive(Debug, PartialEq)]
enum Shown {
    /// The last value sent, unconfirmed until a value is read from the server (PRD 9.6). Shown on
    /// a node that cannot be read too, where nothing else ever replaces it.
    Sent(String),
    Unavailable,
    Read(String),
    Nothing,
}

fn shown_value(t: &crate::state::TreeState, node: &oscq_core::Node, readable: bool) -> Shown {
    if !node.is_method() {
        return Shown::Nothing;
    }
    if let Some(args) = t.pending.get(&node.full_path) {
        return Shown::Sent(traffic::args_text(args));
    }
    if !readable {
        return Shown::Nothing;
    }
    if t.unavailable.contains(&node.full_path) {
        return Shown::Unavailable;
    }
    node.value
        .as_ref()
        .map_or(Shown::Nothing, |v| Shown::Read(widget::value_text(v)))
}

fn leaf_name(node: &oscq_core::Node) -> String {
    node.full_path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("/")
        .to_owned()
}

fn signature_of(node: &oscq_core::Node) -> Option<TypeSignature> {
    match &node.signature {
        Some(s) => Some(s.clone()),
        None if node.type_raw.is_none() => TypeSignature::parse("").ok(),
        None => None,
    }
}

/// A filter hit as its row shows it: its name, and when another hit carries the same name in
/// another container, the path of its own container after it, cut from the left when the column
/// is short, so that the nearest containers, which tell those hits apart, stay in sight
/// ("normalized  .../param/fader"). The matched characters are marked wherever they show; the
/// full path is on hover.
fn hit_label(
    ui: &egui::Ui,
    full_path: &str,
    positions: &[u32],
    width: f32,
    with_container: bool,
) -> LayoutJob {
    let font = egui::FontId::new(style::DATA, egui::FontFamily::Monospace);
    // Monospace: every character, the ellipsis included, is as wide as the others.
    let char_w = ui.fonts_mut(|f| f.glyph_width(&font, 'm')).max(1.0);
    let columns = (width / char_w).floor().max(0.0) as usize;
    let chars: Vec<char> = full_path.chars().collect();
    let cut = chars.iter().rposition(|c| *c == '/').unwrap_or(0);
    let name: String = chars[cut + 1..].iter().collect();
    let parent: String = chars[..cut].iter().collect();
    let gap = "  ";
    let room = columns.saturating_sub(name.chars().count() + gap.len());
    // The parent's characters shown, as an index into `chars`, and whether its head is cut.
    let (from, cut_head) = if parent.chars().count() <= room {
        (0, false)
    } else if room >= 2 {
        // Room for the ellipsis and at least one character; whole segments where possible.
        let keep = room - 1;
        let start = cut - keep;
        let start = chars[start..cut]
            .iter()
            .position(|c| *c == '/')
            .map_or(start, |i| start + i);
        (start, true)
    } else {
        (cut, true)
    };
    let color = ui.visuals().text_color();
    let weak = ui.visuals().weak_text_color();
    let strong = ui.visuals().strong_text_color();
    let format = |c: egui::Color32, marked: bool| TextFormat {
        font_id: font.clone(),
        color: if marked { strong } else { c },
        underline: if marked {
            egui::Stroke::new(1.0, strong)
        } else {
            egui::Stroke::NONE
        },
        ..TextFormat::default()
    };
    let marked = |i: usize| positions.binary_search(&(i as u32)).is_ok();
    let mut job = LayoutJob::default();
    for (i, c) in chars.iter().enumerate().skip(cut + 1) {
        job.append(&c.to_string(), 0.0, format(color, marked(i)));
    }
    if !with_container || parent.is_empty() || (cut_head && from >= cut) {
        return job;
    }
    job.append(gap, 0.0, format(weak, false));
    if cut_head {
        job.append("\u{2026}", 0.0, format(weak, false));
    }
    for (i, c) in chars.iter().enumerate().take(cut).skip(from) {
        job.append(&c.to_string(), 0.0, format(weak, marked(i)));
    }
    job
}

fn keyboard(
    ui: &mut egui::Ui,
    t: &crate::state::TreeState,
    rows: &[Row],
    view: &mut View,
    actions: &mut Vec<Action>,
) {
    let ctx = ui.ctx().clone();
    let typing = ctx.memory(|m| m.focused()).is_some();
    if typing {
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
            && let Some(id) = ctx.memory(|m| m.focused())
        {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        return;
    }
    let pressed = |k| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
    if pressed(Key::Slash) {
        view.focus_filter = true;
        return;
    }
    if pressed(Key::F5) {
        actions.push(match view.selected_path.clone() {
            Some(p) if t.root.find(&p).is_some_and(|n| n.is_container()) => Action::RefreshTree(p),
            Some(p) => Action::RefreshValue(p),
            None => Action::RefreshTree("/".to_owned()),
        });
        actions.push(Action::ReadPeers(PeersScope::Selected));
    }
    let copy = ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
    if copy && let Some(p) = &view.selected_path {
        actions.push(Action::Copy(p.clone()));
    }
    if rows.is_empty() {
        return;
    }
    let path_of = |r: &Row| tree::node_at(&t.root, &r.index).map(|n| n.full_path.clone());
    let pos = view
        .selected_path
        .as_ref()
        .and_then(|p| rows.iter().position(|r| path_of(r).as_ref() == Some(p)));
    let select = |i: usize, view: &mut View| {
        if let Some(p) = rows.get(i).and_then(path_of) {
            view.selected_path = Some(p);
            view.scroll_to_selected = true;
        }
    };
    if pressed(Key::ArrowDown) {
        select(pos.map_or(0, |p| (p + 1).min(rows.len() - 1)), view);
    }
    if pressed(Key::ArrowUp) {
        select(pos.map_or(0, |p| p.saturating_sub(1)), view);
    }
    let Some(pos) = pos else {
        return;
    };
    let row = &rows[pos];
    let Some(node) = tree::node_at(&t.root, &row.index) else {
        return;
    };
    if pressed(Key::ArrowRight) && node.is_container() {
        if t.expanded.contains(&node.full_path) {
            select(pos + 1, view);
        } else {
            actions.push(Action::Toggle(node.full_path.clone()));
        }
    }
    if pressed(Key::ArrowLeft) {
        if node.is_container() && t.expanded.contains(&node.full_path) {
            actions.push(Action::Toggle(node.full_path.clone()));
        } else if row.index.len() > 1 {
            let parent: NodeIndex = row.index[..row.index.len() - 1].to_vec();
            if let Some(i) = rows.iter().position(|r| r.index == parent) {
                select(i, view);
            }
        }
    }
    if pressed(Key::Enter) {
        view.focus_widget = true;
    }
}

// -------------------------------------------------------------------- editing widgets

fn osc_f64(a: &OscType) -> Option<f64> {
    match a {
        OscType::Int(v) => Some(f64::from(*v)),
        OscType::Long(v) => Some(*v as f64),
        OscType::Float(v) => Some(f64::from(*v)),
        OscType::Double(v) => Some(*v),
        _ => None,
    }
}

fn current_f64(node: &oscq_core::Node, pending: Option<&Vec<OscType>>, i: usize) -> Option<f64> {
    match pending {
        Some(p) => p.get(i).and_then(osc_f64),
        None => widget::value_f64(node.value.as_ref(), i),
    }
}

fn current_colour(node: &oscq_core::Node, pending: Option<&Vec<OscType>>) -> Color32 {
    let from_bytes = |[r, g, b, a]: [u8; 4]| Color32::from_rgba_unmultiplied(r, g, b, a);
    if let Some(p) = pending {
        return match p.as_slice() {
            [OscType::Color(c)] => from_bytes([c.red, c.green, c.blue, c.alpha]),
            [a, b, c, d] => {
                let f =
                    |x: &OscType| (osc_f64(x).unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                from_bytes([f(a), f(b), f(c), f(d)])
            }
            _ => Color32::WHITE,
        };
    }
    if let Some(hex) = widget::value_str(node.value.as_ref(), 0)
        && let Some(bytes) = parse_rgba_hex(&hex)
    {
        return from_bytes(bytes);
    }
    let f = |i| {
        (widget::value_f64(node.value.as_ref(), i)
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
            * 255.0)
            .round() as u8
    };
    from_bytes([f(0), f(1), f(2), f(3)])
}

/// Whether a widget interaction sends, and how. `drag_open`: this drag already sent.
fn send_mode(dragged: bool, drag_stopped: bool, moved: bool, drag_open: bool) -> Option<SendMode> {
    if dragged {
        moved.then_some(SendMode::Drag)
    } else if drag_stopped {
        (moved || drag_open).then_some(SendMode::Final)
    } else {
        moved.then_some(SendMode::Final)
    }
}

/// Draws the widget for a node and returns the arguments to send, if the user changed anything.
fn edit_widget(
    ui: &mut egui::Ui,
    node: &oscq_core::Node,
    pending: Option<&Vec<OscType>>,
    view: &mut View,
    focus: bool,
) -> Option<(Vec<OscType>, SendMode)> {
    let path = node.full_path.clone();
    let kind = widget::choose(node);
    let fine = ui.input(|i| i.modifiers.shift);
    // Decided on the value itself, not on `changed()`, which a text edit in progress also
    // reports. A click alone ends a drag too: on release, send only if the value moved, now or
    // through drag sends of this drag. The sent value is no evidence of a drag: on a node that
    // cannot be read it stays, and every click would send it again.
    let drag_open = view.drag_open.contains(&path);
    let decide = |r: &egui::Response, moved: bool| {
        send_mode(r.dragged(), r.drag_stopped(), moved, drag_open)
    };
    let focus_on = |r: &egui::Response| {
        if focus {
            r.request_focus();
        }
    };
    match kind {
        WidgetKind::FloatSlider { min, max } => {
            let mut v = current_f64(node, pending, 0).unwrap_or(min).clamp(min, max);
            let before = v;
            let s = ui.add(egui::Slider::new(&mut v, min..=max).show_value(false));
            let after_slider = v;
            let d = ui.add(
                egui::DragValue::new(&mut v)
                    .update_while_editing(false)
                    .min_decimals(2)
                    .range(min..=max)
                    .speed((max - min) / if fine { 2000.0 } else { 200.0 }),
            );
            focus_on(&s);
            decide(&s, after_slider != before)
                .or_else(|| decide(&d, v != after_slider))
                .map(|m| (vec![OscType::Double(v)], m))
        }
        WidgetKind::FloatDrag => {
            let mut v = current_f64(node, pending, 0).unwrap_or(0.0);
            let before = v;
            let d = ui.add(
                egui::DragValue::new(&mut v)
                    .update_while_editing(false)
                    .min_decimals(2)
                    .speed(if fine { 0.001 } else { 0.01 }),
            );
            focus_on(&d);
            decide(&d, v != before).map(|m| (vec![OscType::Double(v)], m))
        }
        WidgetKind::IntSlider { min, max } => {
            let mut v = current_f64(node, pending, 0)
                .map(|f| f.round() as i64)
                .unwrap_or(min)
                .clamp(min, max);
            let before = v;
            let s = ui.add(
                egui::Slider::new(&mut v, min..=max)
                    .integer()
                    .update_while_editing(false),
            );
            focus_on(&s);
            decide(&s, v != before).map(|m| (vec![OscType::Long(v)], m))
        }
        WidgetKind::IntDrag { min, max } => {
            let mut v = current_f64(node, pending, 0)
                .map_or(0, |f| f.round() as i64)
                .clamp(min, max);
            let before = v;
            let d = ui.add(
                egui::DragValue::new(&mut v)
                    .update_while_editing(false)
                    .range(min..=max)
                    .speed(if fine { 0.05 } else { 0.5 }),
            );
            focus_on(&d);
            decide(&d, v != before).map(|m| (vec![OscType::Long(v)], m))
        }
        WidgetKind::Dropdown { vals } => {
            let current = match pending.and_then(|p| p.first()) {
                Some(OscType::String(s)) => serde_json::Value::String(s.clone()),
                Some(a) => osc_f64(a).map(serde_json::Value::from).unwrap_or_default(),
                None => match node.value.as_ref().and_then(|v| v.entry(0)) {
                    Some(oscq_core::ArgEntry::Value(v)) => v.clone(),
                    _ => serde_json::Value::Null,
                },
            };
            let shown = |v: &serde_json::Value| match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let mut chosen = None;
            let r = egui::ComboBox::from_id_salt(&path)
                .selected_text(shown(&current))
                .width(160.0)
                .show_ui(ui, |ui| {
                    for v in &vals {
                        if ui.selectable_label(*v == current, shown(v)).clicked() {
                            chosen = Some(v.clone());
                        }
                    }
                });
            focus_on(&r.response);
            chosen.map(|v| {
                let arg = match v {
                    serde_json::Value::String(s) => OscType::String(s),
                    serde_json::Value::Number(n) => match n.as_i64() {
                        Some(i) => OscType::Long(i),
                        None => OscType::Double(n.as_f64().unwrap_or(0.0)),
                    },
                    other => OscType::String(other.to_string()),
                };
                (vec![arg], SendMode::Final)
            })
        }
        WidgetKind::Text => {
            let initial = match pending.and_then(|p| p.first()) {
                Some(OscType::String(s)) => s.clone(),
                _ => widget::value_str(node.value.as_ref(), 0).unwrap_or_default(),
            };
            let buf = view.text_buffers.entry(path).or_default();
            buf.follow(ui.ctx(), initial);
            let r = ui.add(egui::TextEdit::singleline(&mut buf.text).desired_width(160.0));
            if r.has_focus() {
                buf.typed_in = Some(r.id);
            }
            focus_on(&r);
            (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                .then(|| (vec![OscType::String(buf.text.clone())], SendMode::Final))
        }
        WidgetKind::Toggle => {
            let mut b = match pending.and_then(|p| p.first()) {
                Some(OscType::Bool(b)) => *b,
                _ => widget::value_bool(node.value.as_ref(), 0).unwrap_or(false),
            };
            let r = ui.checkbox(&mut b, "");
            focus_on(&r);
            r.changed()
                .then(|| (vec![OscType::Bool(b)], SendMode::Final))
        }
        WidgetKind::Momentary => {
            let r = ui.button("send");
            focus_on(&r);
            let arg = match node.signature.as_ref().map(|s| s.args()) {
                Some([ArgType::Tag(TypeTag::Nil)]) => OscType::Nil,
                _ => OscType::Inf,
            };
            r.clicked().then(|| (vec![arg], SendMode::Final))
        }
        WidgetKind::ColourR | WidgetKind::ColourFloats => {
            let mut c = current_colour(node, pending);
            let r = egui::widgets::color_picker::color_edit_button_srgba(
                ui,
                &mut c,
                egui::widgets::color_picker::Alpha::OnlyBlend,
            );
            focus_on(&r);
            r.changed().then(|| {
                let [red, green, blue, alpha] = c.to_srgba_unmultiplied();
                let args = if kind == WidgetKind::ColourR {
                    vec![OscType::Color(OscColor {
                        red,
                        green,
                        blue,
                        alpha,
                    })]
                } else {
                    [red, green, blue, alpha]
                        .iter()
                        .map(|b| OscType::Double(f64::from(*b) / 255.0))
                        .collect()
                };
                (args, SendMode::Drag)
            })
        }
        WidgetKind::Grouped { ranges } => {
            let mut values: Vec<f64> = (0..ranges.len())
                .map(|i| {
                    let v = current_f64(node, pending, i).unwrap_or(0.0);
                    ranges[i].map_or(v, |(a, b)| v.clamp(a, b))
                })
                .collect();
            let mut mode = None;
            for (i, v) in values.iter_mut().enumerate() {
                let before = *v;
                let mut d = egui::DragValue::new(v)
                    .update_while_editing(false)
                    .min_decimals(2)
                    .speed(if fine { 0.001 } else { 0.01 });
                if let Some((a, b)) = ranges[i] {
                    d = d
                        .range(a..=b)
                        .speed((b - a) / if fine { 2000.0 } else { 200.0 });
                }
                let r = ui.add(d);
                if i == 0 {
                    focus_on(&r);
                }
                let moved = *v != before;
                mode = mode.or_else(|| decide(&r, moved));
            }
            mode.map(|m| (values.into_iter().map(OscType::Double).collect(), m))
        }
        WidgetKind::Raw => {
            let buf = &mut view.text_buffers.entry(path).or_default().text;
            let r = ui.add(
                egui::TextEdit::singleline(buf)
                    .hint_text("arguments, space separated")
                    .desired_width(160.0),
            );
            focus_on(&r);
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let sig = signature_of(node)?;
                let words: Vec<&str> = buf.split_whitespace().collect();
                let args: Option<Vec<OscType>> = sig
                    .args()
                    .iter()
                    .enumerate()
                    .map(|(i, ty)| match ty {
                        ArgType::Tag(t) if t.carries_no_payload() => arg_from_text(ty, "").ok(),
                        _ => arg_from_text(ty, words.get(i).copied().unwrap_or("")).ok(),
                    })
                    .collect();
                return args.map(|a| (a, SendMode::Final));
            }
            None
        }
    }
}

// -------------------------------------------------------------------- JSON tab

fn json_tab(
    ui: &mut egui::Ui,
    entry: &ServerEntry,
    view: &mut View,
    io: &tokio::runtime::Handle,
    actions: &mut Vec<Action>,
) {
    let Some(t) = entry.tree.as_ref() else {
        return;
    };
    let key = (entry.server.id, t.version, view.selected_path.clone());
    view.json
        .follow(ui.ctx(), io, &key, || json_source(t, key.2.as_deref()));
    let doc = view.json.shown.as_ref().and_then(|(_, doc)| doc.as_ref());
    // PRD 9.1 holds for a toolbar a tab draws for itself: down to the 640 px minimum no control
    // of it leaves the screen. The button keeps its room, and the line that says what is shown
    // takes what is left and is cut rather than pushing it off. Saving to a file is the File
    // menu's (PRD 9.11).
    ui.horizontal_wrapped(|ui| {
        ui.set_min_height(ROW_H);
        let gap = ui.spacing().item_spacing.x;
        // What the button needs, kept back from the line before the text is given its room.
        let buttons = style::CONTROL_H + gap;
        let room = (ui.max_rect().right() - ui.cursor().min.x - buttons).max(8.0 * GRID);
        let mut said = match &view.selected_path {
            Some(p) => format!("Subtree at {p}, as received"),
            None => "Whole document, as received".to_owned(),
        };
        if doc.is_some() && view.json.job.is_some() {
            said.push_str(", a newer text being laid out");
        }
        ui.add_sized(
            egui::vec2(room, style::CONTROL_H),
            egui::Label::new(said.clone())
                .truncate()
                .halign(egui::Align::LEFT),
        )
        .on_hover_text(said);
        let copy = ui
            .add_enabled_ui(doc.is_some(), |ui| {
                glyph::icon_button(ui, glyph::Icon::Copy, "json_copy")
            })
            .inner
            .on_hover_text("Copy the document to the clipboard");
        if let Some(doc) = doc
            && copy.clicked()
        {
            actions.push(Action::Copy(doc.exact.clone()));
        }
    });
    let Some(doc) = doc else {
        ui.weak(if view.json.job.is_some() {
            "Laying out the text"
        } else {
            "The text could not be laid out"
        });
        return;
    };
    if let Some(n) = &doc.note {
        ui.weak(n);
    }
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
    let dark = ui.visuals().dark_mode;
    let lines = &doc.lines;
    egui::ScrollArea::both()
        .auto_shrink(false)
        .show_rows(ui, row_h, lines.len(), |ui, range| {
            for line in &lines[range] {
                ui.label(json_line(line, dark));
            }
        });
}

/// The line the JSON tab puts above a node renamed since the body it is shown from arrived.
fn received_note(received: &str, now: &str) -> String {
    format!("received as {received}, renamed {now} since; its FULL_PATH is the one received")
}

/// Where the exact received text of a selection is read.
struct JsonSource {
    raw: Arc<str>,
    /// The names that lead to the node in `raw`; `None` for the whole of it.
    names: Option<Vec<String>>,
    note: Option<String>,
}

impl JsonSource {
    /// The text and the note above it. It reads through the whole body: never on the UI thread.
    fn read(self) -> (String, Option<String>) {
        let Some(names) = &self.names else {
            return (self.raw.to_string(), self.note);
        };
        match json_view::raw_subtree(&self.raw, names) {
            Some(s) => (s.to_owned(), self.note),
            None => (
                self.raw.to_string(),
                Some("subtree not found in the received text, whole body shown".into()),
            ),
        }
    }
}

/// The exact received text for the selection: from the nearest subtree fetched on its own, or
/// from the root document. A node the server renamed since that body arrived is in it under
/// the path it had then: it is looked up there, and the note says so, its `FULL_PATH` in the
/// text being the one received.
fn json_source(t: &crate::state::TreeState, selected: Option<&str>) -> JsonSource {
    let whole = |note: Option<String>| JsonSource {
        raw: t.raw.clone(),
        names: None,
        note,
    };
    let Some(sel) = selected else {
        return whole(None);
    };
    let Some(index) = tree::find(&t.root, sel) else {
        return whole(Some("selection not found, whole document shown".into()));
    };
    let names = tree::names_at(&t.root, &index).unwrap_or_default();
    // Walk from the selection up to the root, looking for a subtree body fetched on its own.
    for depth in (0..=index.len()).rev() {
        let path = tree::node_at(&t.root, &index[..depth]).map(|n| n.full_path.clone());
        let body = match (depth, &path) {
            (0, _) => Some((t.raw.clone(), 0)),
            (_, Some(p)) => t.raw_subtrees.get(p).map(|b| (b.text.clone(), b.since)),
            _ => None,
        };
        let Some((raw, since)) = body else {
            continue;
        };
        let received = t.received_path(sel, since);
        let names = if received == sel {
            names[depth..].to_vec()
        } else {
            // The names it had in that body, below the node the body is of. A node a rename
            // brought under that one since is not in it: a body further up may hold it.
            let holder = t.received_path(path.as_deref().unwrap_or("/"), since);
            let below = if holder == "/" {
                Some(received.as_str())
            } else {
                received
                    .strip_prefix(holder.as_str())
                    .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            let Some(below) = below else {
                continue;
            };
            below
                .split('/')
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let note = (received != sel).then(|| received_note(&received, sel));
        return JsonSource {
            raw,
            names: Some(names),
            note,
        };
    }
    whole(None)
}

fn json_line(line: &Line, dark: bool) -> LayoutJob {
    let mut job = LayoutJob::default();
    let font = FontId::monospace(12.0);
    // One signal colour, and it is not spent on syntax: the document is drawn in the palette's
    // greys alone, the structure quiet and the values bright (the human's decision of
    // 2026-11-17). Nothing in a document is live or wants attention.
    let p = if dark { &style::DARK } else { &style::LIGHT };
    let colour = |k: Token| match k {
        Token::Str | Token::Number => p.text,
        Token::Key => p.body,
        Token::Literal => p.label,
        Token::Punct => p.dim,
    };
    job.append(
        &"  ".repeat(line.indent),
        0.0,
        TextFormat::simple(font.clone(), p.dim),
    );
    for (k, text) in &line.tokens {
        job.append(text, 0.0, TextFormat::simple(font.clone(), colour(*k)));
    }
    job
}

// -------------------------------------------------------------------- traffic tab

fn traffic_tab(ui: &mut egui::Ui, entry: &mut ServerEntry, view: &mut View, started: Instant) {
    use traffic::DirFilter;
    // Wrapped, as the toolbar of the tabs is (PRD 9.1): at the 640 px minimum the centre pane
    // keeps 224 points, and this row asked for about 400 on one line, which cut the direction
    // bar mid word and put Pause and Clear off screen. Wrapping is the whole fix: the
    // filter's 192 points fit the 224 on a line of their own, and the rest follows underneath.
    ui.horizontal_wrapped(|ui| {
        ui.set_min_height(ROW_H);
        let filter_w = 48.0 * GRID;
        ui.add(
            egui::TextEdit::singleline(&mut view.traffic_filter)
                .font(egui::TextStyle::Monospace)
                .hint_text("filter path or type tags")
                .desired_width(filter_w),
        );
        ui.spacing_mut().item_spacing.x = 0.0;
        style::segmented(
            ui,
            &mut view.traffic_dir,
            &[
                (DirFilter::All, "all", "Both directions"),
                (DirFilter::In, "in", "Values received"),
                (DirFilter::Out, "out", "Messages sent"),
            ],
        );
        ui.spacing_mut().item_spacing.x = style::ITEM_GAP;
        ui.add_space(GROUP_GAP);
        let mut paused = entry.traffic.paused();
        if ui.toggle_value(&mut paused, style::caps("Pause")).changed() {
            entry.traffic.set_paused(paused);
        }
        if ui.button(style::caps("Clear")).clicked() {
            entry.traffic.clear();
        }
        ui.add_space(GROUP_GAP);
        ui.weak(format!(
            "{} of max {} kept",
            entry.traffic.len(),
            traffic::CAPACITY
        ));
    });
    ui.add_space(style::ITEM_GAP);
    if entry.traffic.is_empty() {
        ui.weak("No traffic yet. Every message sent, and every value received over the WebSocket, is logged here.");
        return;
    }
    // One line per record; a block opens to its messages, indented under it.
    let records = entry.traffic.view(&view.traffic_filter, view.traffic_dir);
    let mut lines: Vec<(Option<Instant>, String)> = Vec::with_capacity(records.len());
    for r in &records {
        if r.block.is_empty() {
            lines.push((None, traffic::line(started, r)));
        } else {
            let open = view.traffic_open.contains(&r.at);
            let mark = if open { "-" } else { "+" };
            lines.push((Some(r.at), format!("{mark} {}", traffic::line(started, r))));
            if open {
                lines.extend(r.block.iter().map(|m| (None, traffic::block_line(m))));
            }
        }
    }
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::both()
        .auto_shrink(false)
        .stick_to_bottom(true)
        .show_rows(ui, row_h, lines.len(), |ui, range| {
            for (block, text) in &lines[range] {
                // One line a record, however narrow the pane: the scroll area goes both ways
                // and its bar is how the rest of a line is reached. Left to wrap, a record
                // became two lines at the 640 px minimum and the log stopped being scannable.
                // Until the toolbar above wrapped, the width it forced on this area hid that:
                // the lines did not wrap, they were cut with no way to reach what was cut.
                let label = |text: &str| {
                    egui::Label::new(style::data(text)).wrap_mode(egui::TextWrapMode::Extend)
                };
                match block {
                    Some(at) => {
                        let r = ui.add(label(text.as_str()).sense(egui::Sense::click()));
                        if r.on_hover_text("Click to show or hide the messages")
                            .clicked()
                            && !view.traffic_open.remove(at)
                        {
                            view.traffic_open.insert(*at);
                        }
                    }
                    None => {
                        ui.add(label(text.as_str()));
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use oscq_core::{Access, AttributeReply, DiscoveredServer, Origin, parse_document};

    struct Harness {
        ctx: egui::Context,
        app: InspectorApp,
        commands: flume::Receiver<Command>,
        events: flume::Sender<Event>,
        _rt: tokio::runtime::Runtime,
        /// The window's size for `frame` and `frame_at`: 1100 by 700, the default window.
        size: egui::Vec2,
    }

    fn harness() -> Harness {
        harness_with(Config::default())
    }

    fn harness_with(config: Config) -> Harness {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (cmd_tx, cmd_rx) = flume::unbounded();
        let (ev_tx, ev_rx) = flume::unbounded();
        let ctx = egui::Context::default();
        let mut app = InspectorApp::with_backend(
            &ctx,
            Backend {
                commands: cmd_tx,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            config,
            None,
        );
        app.started = Instant::now() - Duration::from_secs(10);
        Harness {
            ctx,
            app,
            commands: cmd_rx,
            events: ev_tx,
            _rt: rt,
            size: egui::vec2(1100.0, 700.0),
        }
    }

    impl Harness {
        fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
            self.frame_sized(self.size, events)
        }

        /// One frame in a window of `size`.
        fn frame_sized(&mut self, size: egui::Vec2, events: Vec<egui::Event>) -> egui::FullOutput {
            let input = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..egui::RawInput::default()
            };
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| app.frame(ui));
            // No renderer here: consume the texture uploads as one would.
            out.textures_delta.clear();
            out
        }

        /// One frame at an explicit time, in seconds, as an event loop would run it.
        fn frame_at(&mut self, time: f64, events: Vec<egui::Event>) -> egui::FullOutput {
            let input = egui::RawInput {
                events,
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                ..egui::RawInput::default()
            };
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| app.frame(ui));
            out.textures_delta.clear();
            out
        }

        /// Frames an event loop runs from `time` on: the next one at once for a repaint asked
        /// with no delay, after the delay otherwise, until none is asked for. `moves` are pointer
        /// positions fed one per frame first. Returns the frames run, the time reached, and where
        /// each repaint was asked for.
        fn frames_until_idle(
            &mut self,
            mut time: f64,
            moves: &[egui::Pos2],
        ) -> (usize, f64, Vec<String>) {
            let mut frames = 0;
            let mut causes = Vec::new();
            let mut pending: std::collections::VecDeque<egui::Pos2> =
                moves.iter().copied().collect();
            loop {
                let events = pending
                    .pop_front()
                    .map(|p| vec![egui::Event::PointerMoved(p)])
                    .unwrap_or_default();
                let moving = !events.is_empty();
                let out = self.frame_at(time, events);
                frames += 1;
                causes.extend(self.ctx.repaint_causes().iter().map(|c| c.to_string()));
                let delay = idle_delay(&out);
                if delay == Duration::MAX && !moving && pending.is_empty() {
                    return (frames, time, causes);
                }
                assert!(frames < 2000, "never idle: {causes:?}");
                time += delay.as_secs_f64().clamp(1.0 / 60.0, 10.0);
            }
        }

        fn key(&mut self, key: Key) {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }]);
            self.frame(Vec::new());
        }

        fn sent(&self) -> Vec<Command> {
            self.commands.try_iter().collect()
        }
    }

    fn server() -> DiscoveredServer {
        DiscoveredServer {
            id: ServerId::next(),
            kind: ServiceKind::OscQuery,
            name: "OSCQuery Helper".into(),
            host: "127.0.0.1".into(),
            port: 2345,
            addresses: Vec::new(),
            origin: Origin::Mdns {
                instance: "OSCQuery Helper".into(),
                service_type: "_oscjson._tcp.local.".into(),
            },
            stale: false,
        }
    }

    fn idle_delay(out: &egui::FullOutput) -> Duration {
        out.viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .unwrap()
    }

    #[test]
    fn no_repaint_when_idle() {
        let mut h = harness();
        h.events.send(Event::ServerFound(server())).unwrap();
        for _ in 0..5 {
            h.frame(Vec::new());
        }
        let out = h.frame(Vec::new());
        assert_eq!(
            idle_delay(&out),
            Duration::MAX,
            "an idle frame asks for no repaint"
        );
        assert_eq!(h.app.state.servers.len(), 1);
    }

    #[test]
    fn event_flood_is_drained_over_several_frames() {
        let mut h = harness();
        let s = server();
        h.events.send(Event::ServerFound(s.clone())).unwrap();
        for _ in 0..(EVENTS_PER_FRAME * 2) {
            h.events.send(Event::ServerChanged(s.clone())).unwrap();
        }
        let out = h.frame(Vec::new());
        assert!(!h.app.backend.events.is_empty(), "bounded per frame");
        assert_eq!(idle_delay(&out), Duration::ZERO, "comes back for the rest");
        h.frame(Vec::new());
        h.frame(Vec::new());
        assert!(h.app.backend.events.is_empty());
    }

    #[test]
    fn select_connects_and_keyboard_expands_with_a_subtree_fetch() {
        let mut h = harness();
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        assert!(matches!(h.sent().as_slice(), [Command::Connect { .. }]));

        let raw = r#"{"FULL_PATH":"/","CONTENTS":{"test":{"FULL_PATH":"/test","CONTENTS":{"my_float":{"FULL_PATH":"/test/my_float","TYPE":"f","ACCESS":3,"VALUE":[0.5],"RANGE":[{"MIN":0,"MAX":1}]}}}}}"#;
        h.events
            .send(Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(raw),
                report: parse_document(raw.as_bytes()).unwrap(),
            })
            .unwrap();
        h.frame(Vec::new());
        h.key(Key::ArrowDown);
        assert_eq!(h.app.view.selected_path.as_deref(), Some("/test"));
        h.key(Key::ArrowRight);
        let t = h.app.state.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.expanded.contains("/test"));
        assert!(matches!(
            h.sent().as_slice(),
            [Command::RefreshTree { from_path, .. }] if from_path == "/test"
        ));
        h.key(Key::ArrowDown);
        assert_eq!(h.app.view.selected_path.as_deref(), Some("/test/my_float"));
        h.key(Key::ArrowLeft);
        assert_eq!(h.app.view.selected_path.as_deref(), Some("/test"));
        h.key(Key::ArrowLeft);
        let t = h.app.state.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(!t.expanded.contains("/test"), "collapsed");
        h.key(Key::ArrowRight);
        assert!(
            h.sent().is_empty(),
            "subtree fetched once, not on every expand"
        );
    }

    #[test]
    fn sends_are_rate_limited_final_always_sent_and_refreshed() {
        let mut h = harness();
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        let req = |v: f64| SendReq {
            server_id: id,
            path: OscPath::parse("/test/my_float").unwrap(),
            signature: TypeSignature::parse("f").unwrap(),
            args: vec![OscType::Double(v)],
            readable: true,
        };
        let ctx = h.ctx.clone();
        h.app.act(&ctx, Action::Send(req(0.1), SendMode::Drag));
        h.app.act(&ctx, Action::Send(req(0.2), SendMode::Drag));
        h.app.act(&ctx, Action::Send(req(0.3), SendMode::Drag));
        let first: Vec<Command> = h.sent();
        assert_eq!(first.len(), 1, "one per interval while dragging");
        assert!(matches!(
            &first[0],
            Command::SendOsc {
                refresh_after: false,
                ..
            }
        ));
        h.app.act(&ctx, Action::Send(req(0.4), SendMode::Final));
        let fin = h.sent();
        assert!(matches!(
            fin.as_slice(),
            [Command::SendOsc { refresh_after: true, args, .. }] if args == &vec![OscType::Double(0.4)]
        ));
        std::thread::sleep(INTERVAL * 2);
        h.frame(Vec::new());
        assert!(
            h.sent().is_empty(),
            "held drag value dropped after the final one"
        );
    }

    #[test]
    fn a_click_without_move_sends_nothing_a_release_after_drag_sends_final() {
        assert_eq!(send_mode(false, true, false, false), None, "plain click");
        assert_eq!(
            send_mode(false, true, false, true),
            Some(SendMode::Final),
            "release after drag sends"
        );
        assert_eq!(send_mode(true, false, true, false), Some(SendMode::Drag));
        assert_eq!(send_mode(true, false, false, true), None);
        assert_eq!(send_mode(false, false, true, false), Some(SendMode::Final));
    }

    fn sent_long(cmds: &[Command]) -> i64 {
        match cmds {
            [
                Command::SendOsc {
                    refresh_after: false,
                    args,
                    ..
                },
            ] => match args.as_slice() {
                [OscType::Long(v)] => *v,
                other => panic!("unexpected arguments {other:?}"),
            },
            other => panic!("expected one send without refresh, got {other:?}"),
        }
    }

    /// The real Helper: `/test/my_longlong` is `h`, ACCESS 2, RANGE 0 to 100, no VALUE, and a value
    /// query answers `{}`.
    #[test]
    fn a_sent_value_stays_shown_on_a_write_only_node() {
        let root = include_str!("../../../tests/fixtures/helper-root.json");
        let host = include_str!("../../../tests/fixtures/helper-hostinfo.json");
        let path = "/test/my_longlong";
        let mut h = harness();
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        let ctx = h.ctx.clone();
        h.app.act(&ctx, Action::SelectServer(id));
        let (info, diagnostics) = oscq_core::HostInfo::parse(host.as_bytes()).unwrap();
        let destination = info.osc_destination("127.0.0.1", 2345);
        let tree_loaded = || Event::TreeLoaded {
            server_id: id,
            raw: Arc::from(root),
            report: parse_document(root.as_bytes()).unwrap(),
        };
        h.events
            .send(Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            })
            .unwrap();
        h.events.send(tree_loaded()).unwrap();
        // The service's order: the tree, then the connection is up.
        h.events
            .send(Event::TransportState {
                server_id: id,
                state: oscq_core::TransportState::HttpOnly,
            })
            .unwrap();
        h.frame(Vec::new());
        h.app.act(&ctx, Action::Toggle("/test".into()));
        h.app.view.selected_path = Some(path.into());
        h.frame(Vec::new());
        h.sent();

        h.key(Key::Enter);
        h.key(Key::ArrowRight);
        let first = sent_long(&h.sent());
        assert!(first > 0, "moved off the minimum");

        let sub = r#"{"FULL_PATH":"/test","CONTENTS":{"my_longlong":{"FULL_PATH":"/test/my_longlong","TYPE":"h","ACCESS":2,"VALUE":[0],"RANGE":[{"MIN":0,"MAX":100}]}}}"#;
        for event in [
            Event::ValueChanged {
                server_id: id,
                path: path.into(),
                value: AttributeReply::Unsupported,
            },
            Event::ValueChanged {
                server_id: id,
                path: path.into(),
                value: AttributeReply::NoContent,
            },
            Event::SubtreeLoaded {
                server_id: id,
                path: "/test".into(),
                raw: Arc::from(sub),
                report: parse_document(sub.as_bytes()).unwrap(),
            },
            tree_loaded(),
        ] {
            h.events.send(event).unwrap();
            h.frame(Vec::new());
            h.frame(Vec::new());
            let t = h.app.state.entry(id).unwrap().tree.as_ref().unwrap();
            let node = t.root.find(path).unwrap();
            assert_eq!(
                shown_value(t, node, false),
                Shown::Sent(first.to_string()),
                "still the sent value, unconfirmed"
            );
            assert_eq!(
                current_f64(node, t.pending.get(path), 0),
                Some(first as f64),
                "the widget stays where it was put"
            );
        }
        // Listens follow the rows on screen; what matters is that nothing is sent or read again.
        let sent: Vec<Command> = h
            .sent()
            .into_iter()
            .filter(|c| !matches!(c, Command::Listen { .. } | Command::Ignore { .. }))
            .collect();
        assert!(sent.is_empty(), "no refresh, no send again: {sent:?}");

        h.key(Key::Enter);
        h.key(Key::ArrowRight);
        assert!(
            sent_long(&h.sent()) > first,
            "the next step starts from the sent value"
        );
    }

    /// A flat tree of `n` methods `/p000`... and one container `/g`.
    fn flat_tree(n: usize) -> String {
        let mut items: Vec<String> = (0..n)
            .map(|i| {
                format!(
                    r#""p{i:03}":{{"FULL_PATH":"/p{i:03}","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}"#
                )
            })
            .collect();
        items.push(
            r#""g":{"FULL_PATH":"/g","CONTENTS":{"x":{"FULL_PATH":"/g/x","TYPE":"f"}}}"#.into(),
        );
        format!(r#"{{"FULL_PATH":"/","CONTENTS":{{{}}}}}"#, items.join(","))
    }

    fn connected(h: &mut Harness, doc: &str) -> ServerId {
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        h.events
            .send(Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(doc),
                report: parse_document(doc.as_bytes()).unwrap(),
            })
            .unwrap();
        h.events
            .send(Event::TransportState {
                server_id: id,
                state: oscq_core::TransportState::HttpOnly,
            })
            .unwrap();
        id
    }

    /// A server at `host:port`, connected with `HOST_INFO` sending OSC to it and `doc` loaded.
    fn controllable(h: &mut Harness, host: &str, port: u16, name: &str, doc: &str) -> ServerId {
        let s = DiscoveredServer {
            id: ServerId::next(),
            kind: ServiceKind::OscQuery,
            name: name.into(),
            host: host.into(),
            port,
            addresses: Vec::new(),
            origin: Origin::Manual,
            stale: false,
        };
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        // It declares the name it is listed under, as a server usually does.
        let host_info = format!(r#"{{"NAME":"{name}","EXTENSIONS":{{"VALUE":true}}}}"#);
        let (info, diagnostics) = oscq_core::HostInfo::parse(host_info.as_bytes()).unwrap();
        let destination = info.osc_destination(host, port);
        for event in [
            Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            },
            Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(doc),
                report: parse_document(doc.as_bytes()).unwrap(),
            },
            Event::TransportState {
                server_id: id,
                state: oscq_core::TransportState::HttpOnly,
            },
        ] {
            h.events.send(event).unwrap();
        }
        h.frame(Vec::new());
        id
    }

    /// PRD 9.1: a manual entry is removed with its history line and its saved OSC port; a
    /// discovered server has no remove button and is not removed.
    #[test]
    fn a_manual_entry_is_removed_with_its_osc_port_a_discovered_one_is_not() {
        let mut h = harness_with(Config {
            manual_entries: vec!["localhost:30339".into(), "10.0.0.2:2345".into()],
            osc_ports: [("localhost:30339".to_owned(), 30338)].into(),
            last_selected: Some("localhost:30339".into()),
            ..Config::default()
        });
        let discovered = server();
        let discovered_id = discovered.id;
        h.events.send(Event::ServerFound(discovered)).unwrap();
        // The remove button is an icon since the visual refresh, so it is found by its id and
        // not by a text, and its strokes must really be painted: a frame on screen.
        let out = h.frame(Vec::new());
        let removable = ["localhost:30339", "10.0.0.2:2345"];
        for key in removable {
            let rect = icon_place(&h, &format!("remove {key}"));
            assert!(
                !strokes_inside(&out, rect).is_empty(),
                "the remove icon of {key} drawn inside {rect:?}"
            );
        }
        assert!(
            icon_drawn(&h, "remove 127.0.0.1:2345").is_none(),
            "no remove button for the discovered server"
        );
        let local = h
            .app
            .state
            .servers
            .iter()
            .find(|e| e.key() == "localhost:30339")
            .unwrap()
            .server
            .id;
        assert_eq!(h.app.state.selected, Some(local));
        h.sent();

        h.app.act(&h.ctx.clone(), Action::RemoveManual(local));
        assert!(h.app.state.entry(local).is_none());
        assert_eq!(h.app.state.selected, None);
        assert_eq!(h.app.config.manual_entries, ["10.0.0.2:2345"]);
        assert!(
            h.app.config.osc_ports.is_empty(),
            "its OSC port goes with it"
        );
        assert_eq!(h.app.config.last_selected, None);
        assert!(matches!(
            h.sent().as_slice(),
            [Command::Disconnect { server_id }] if *server_id == local
        ));
        assert_eq!(h.app.history.len(), 1);

        h.app
            .act(&h.ctx.clone(), Action::RemoveManual(discovered_id));
        assert!(
            h.app.state.entry(discovered_id).is_some(),
            "a discovered server stays: it would come back"
        );
        // Twice: `Context::read_response` falls back to the pass before when this one has no
        // such widget, so one frame after a removal would still answer with the old place.
        h.frame(Vec::new());
        h.frame(Vec::new());
        assert!(
            icon_drawn(&h, "remove localhost:30339").is_none(),
            "the entry that was removed has no button left"
        );
        assert!(
            icon_drawn(&h, "remove 10.0.0.2:2345").is_some(),
            "the entry that stays keeps its button"
        );
    }

    /// PRD 9.1: a discovered server no longer advertised can be removed, one at a time or all
    /// at once; one still advertised cannot; a removed one comes back when it is advertised
    /// again; the list can be exported as JSON.
    #[test]
    fn stale_servers_are_forgotten_and_come_back_and_the_list_exports() {
        let mut h = harness();
        let live = server();
        let mut gone = server();
        gone.name = "load_demo".into();
        gone.port = 5000;
        let (live_id, gone_id) = (live.id, gone.id);
        h.events.send(Event::ServerFound(live.clone())).unwrap();
        h.events.send(Event::ServerFound(gone.clone())).unwrap();
        h.frame(Vec::new());
        gone.stale = true;
        h.events.send(Event::ServerStale(gone.clone())).unwrap();
        let out = h.frame(Vec::new());
        h.frame(Vec::new());

        let rect = icon_place(&h, "forget 127.0.0.1:5000");
        assert!(
            !strokes_inside(&out, rect).is_empty(),
            "the stale server has its remove icon, drawn inside {rect:?}"
        );
        assert!(
            icon_drawn(&h, "forget 127.0.0.1:2345").is_none(),
            "a server still advertised has none"
        );

        let json: serde_json::Value =
            serde_json::from_str(&servers_json(&h.app.state.servers)).unwrap();
        let list = json["servers"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        let stale = list.iter().find(|s| s["port"] == 5000).unwrap();
        assert_eq!(stale["advertised"], false);
        assert_eq!(stale["state"], "stale");
        assert_eq!(stale["origin"], "discovered");

        h.sent();
        h.app.act(&h.ctx.clone(), Action::ForgetStale(live_id));
        assert!(
            h.app.state.entry(live_id).is_some(),
            "an advertised server is not forgotten"
        );
        h.app.act(&h.ctx.clone(), Action::ForgetAllStale);
        assert!(
            h.app.state.entry(gone_id).is_none(),
            "the stale server is gone"
        );
        assert!(h.app.state.entry(live_id).is_some(), "the live one stays");
        assert!(matches!(
            h.sent().as_slice(),
            [Command::Disconnect { server_id }] if *server_id == gone_id
        ));

        gone.stale = false;
        h.events.send(Event::ServerChanged(gone)).unwrap();
        h.frame(Vec::new());
        assert!(
            h.app.state.entry(gone_id).is_some_and(|e| !e.server.stale),
            "advertised again, it comes back"
        );
    }

    /// A scratch folder of its own for a test, removed by the test.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oscq-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Removes a test's scratch folder once nothing of the app can write into it any more. The
    /// window saves its config in a blocking task on the harness's runtime, which a test waiting
    /// for a file job does not wait for: the folder removed while a save is still writing there
    /// fails with ENOTEMPTY. The harness is dropped first, and its runtime returns from its drop
    /// once each of those tasks has finished, or was cancelled before it started.
    fn remove_scratch(h: Harness, dir: &std::path::Path) {
        drop(h);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A dialog that answers `path`, and the asks it was given.
    fn answering(path: PathBuf) -> (Picker, Arc<std::sync::Mutex<Vec<Ask>>>) {
        let asked: Arc<std::sync::Mutex<Vec<Ask>>> = Arc::default();
        let seen = Arc::clone(&asked);
        let picker = Picker::new(move |ask| {
            seen.lock().unwrap().push(ask);
            let p = path.clone();
            Box::pin(async move { Some(p) })
        });
        (picker, asked)
    }

    /// Frames until the file job in progress has come back.
    fn until_filed(h: &mut Harness) {
        for _ in 0..1000 {
            h.frame(Vec::new());
            if !h.app.view.file_busy {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the file job never came back");
    }

    fn file(h: &mut Harness, job: FileJob) {
        h.app.act(&h.ctx.clone(), Action::File(job));
        until_filed(h);
    }

    fn sample_preset(server: &str, value: f64) -> presets::Preset {
        presets::Preset {
            server: server.into(),
            server_name: "rig".into(),
            values: vec![presets::PresetValue {
                path: "/a".into(),
                type_tags: "f".into(),
                args: vec![presets::PresetArg::Float(value)],
            }],
        }
    }

    /// PRD 9.11: Save Project writes what the project holds; Open Project puts it back whole,
    /// manual servers included, and keeps the project it replaces beside the exports first.
    #[test]
    fn a_project_saved_opens_again_and_the_one_it_replaces_is_kept() {
        let dir = scratch("project");
        let mut config = Config {
            manual_entries: vec!["10.0.0.2:5678".into()],
            ..Config::default()
        };
        config.osc_ports.insert("10.0.0.2:5678".into(), 9001);
        config
            .presets
            .insert(2, sample_preset("10.0.0.2:5678", 0.5));
        let mut h = harness_with(config);
        h.app.config_dir = Some(dir.join("config"));
        let path = dir.join("rig.oscqi");
        let (picker, asked) = answering(path.clone());
        h.app.picker = picker;
        file(&mut h, FileJob::SaveProject);
        assert!(
            Project::parse(&std::fs::read(&path).unwrap()).is_ok(),
            "{:?}",
            h.app.view.note
        );
        assert!(asked.lock().unwrap()[0].save);

        // The project changes: another manual server, another preset, the port gone.
        let ctx = h.ctx.clone();
        h.app.act(&ctx, Action::ClearSlot(2));
        h.app.config.osc_ports.clear();
        h.app
            .config
            .presets
            .insert(7, sample_preset("other:1", 0.9));
        let other = ManualEntry::parse("other.local:1").unwrap();
        h.app.history.remember(other.clone());
        h.app.config.manual_entries = vec![other.to_string(), "10.0.0.2:5678".into()];
        let other_id = h.app.state.add_manual(other.to_server());
        h.sent();

        file(&mut h, FileJob::OpenProject);
        assert!(!asked.lock().unwrap()[1].save, "an open dialog");
        assert_eq!(h.app.config.manual_entries, ["10.0.0.2:5678"]);
        assert_eq!(h.app.config.osc_ports.get("10.0.0.2:5678"), Some(&9001));
        assert_eq!(
            h.app.config.presets.keys().copied().collect::<Vec<_>>(),
            [2]
        );
        let manual: Vec<String> = h
            .app
            .state
            .servers
            .iter()
            .filter(|e| e.server.origin == Origin::Manual)
            .map(|e| e.key())
            .collect();
        assert_eq!(
            manual,
            ["10.0.0.2:5678"],
            "the list holds the project's servers"
        );
        assert!(
            h.sent()
                .iter()
                .any(|c| matches!(c, Command::Disconnect { server_id } if *server_id == other_id)),
            "a manual server the project does not have is disconnected"
        );

        // The project replaced is kept, whole, in the exports folder.
        let kept: Vec<PathBuf> = std::fs::read_dir(dir.join("config").join("exports"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        let replaced = Project::parse(&std::fs::read(&kept[0]).unwrap()).unwrap();
        assert_eq!(replaced.presets.keys().copied().collect::<Vec<_>>(), [7]);
        assert_eq!(replaced.manual_entries.len(), 2);
        let note = h.app.view.note.clone().unwrap();
        assert!(note.contains("kept in"), "{note}");
        remove_scratch(h, &dir);
    }

    /// PRD 9.11: a file that is not a project opens nothing, and says why.
    #[test]
    fn a_file_that_is_not_a_project_changes_nothing() {
        let dir = scratch("not-project");
        let path = dir.join("presets.json");
        let mut bank = std::collections::BTreeMap::new();
        bank.insert(1, sample_preset("a:1", 0.1));
        std::fs::write(&path, project::presets_bytes(&bank)).unwrap();
        let mut h = harness_with(Config {
            manual_entries: vec!["10.0.0.2:5678".into()],
            ..Config::default()
        });
        h.app.config_dir = Some(dir.join("config"));
        h.app.picker = answering(path).0;
        file(&mut h, FileJob::OpenProject);
        assert_eq!(h.app.config.manual_entries, ["10.0.0.2:5678"]);
        assert!(h.app.config.presets.is_empty());
        assert!(
            h.app.view.note.as_deref().unwrap().contains("not opened"),
            "{:?}",
            h.app.view.note
        );
        assert!(
            !dir.join("config").join("exports").exists(),
            "nothing replaced, nothing kept"
        );
        remove_scratch(h, &dir);
    }

    /// PRD 9.11: a server list imports as manual entries, those not listed yet, as many as the
    /// list holds, and says what it left out.
    #[test]
    fn a_server_list_imports_as_manual_entries_up_to_the_limit() {
        let dir = scratch("servers");
        let path = dir.join("servers.json");
        let list = serde_json::json!({
            "format": project::SERVERS_FORMAT,
            "version": 1,
            "servers": [
                {"host": "127.0.0.1", "port": 2345},
                {"host": "a.local", "port": 1},
                {"host": "b.local", "port": 2},
                {"host": "osc.local", "port": 3, "kind": "osc"},
            ]
        });
        std::fs::write(&path, list.to_string()).unwrap();
        // Room for one more: the list holds HISTORY_LEN.
        let full: Vec<String> = (1..oscq_discovery::HISTORY_LEN as u16)
            .map(|i| format!("h{i}.local:{i}"))
            .collect();
        let mut h = harness_with(Config {
            manual_entries: full,
            ..Config::default()
        });
        // The first server of the file is already listed, as a discovered one.
        h.events.send(Event::ServerFound(server())).unwrap();
        h.frame(Vec::new());
        h.app.picker = answering(path).0;
        file(&mut h, FileJob::ImportServers);
        let note = h.app.view.note.clone().unwrap();
        assert!(note.contains("1 servers added"), "{note}");
        assert!(note.contains("1 already listed"), "{note}");
        assert!(note.contains("1 not added"), "{note}");
        assert!(note.contains("1 skipped"), "{note}");
        assert_eq!(
            h.app.config.manual_entries.len(),
            oscq_discovery::HISTORY_LEN
        );
        assert_eq!(h.app.config.manual_entries[0], "a.local:1");
        assert!(
            h.app
                .state
                .servers
                .iter()
                .any(|e| e.server.origin == Origin::Manual && e.key() == "a.local:1")
        );
        remove_scratch(h, &dir);
    }

    /// PRD 9.11: a preset bank replaces every slot, the empty ones included, and the mark of the
    /// slot last recalled goes.
    #[test]
    fn imported_presets_replace_every_slot() {
        let dir = scratch("presets");
        let path = dir.join("bank.json");
        let mut bank = std::collections::BTreeMap::new();
        bank.insert(4, sample_preset("a:1", 0.4));
        std::fs::write(&path, project::presets_bytes(&bank)).unwrap();
        let mut config = Config::default();
        config.presets.insert(1, sample_preset("b:2", 0.1));
        let mut h = harness_with(config);
        h.app.view.preset_recalled = Some(1);
        h.app.picker = answering(path.clone()).0;
        file(&mut h, FileJob::ImportPresets);
        assert_eq!(h.app.config.presets, bank, "{:?}", h.app.view.note);
        assert_eq!(h.app.view.preset_recalled, None);

        // And the bank exports as it was read.
        let out = dir.join("out.json");
        h.app.picker = answering(out.clone()).0;
        file(&mut h, FileJob::ExportPresets);
        assert_eq!(
            project::parse_presets(&std::fs::read(&out).unwrap()).unwrap(),
            bank
        );
        remove_scratch(h, &dir);
    }

    /// PRD 9.11: a cancelled dialog changes nothing; a second item while a dialog is open
    /// opens no second one; an export with nothing to export opens none and says why.
    #[test]
    fn a_cancelled_dialog_changes_nothing_and_one_dialog_opens_at_a_time() {
        let mut h = harness();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = flume::bounded::<Option<PathBuf>>(1);
        let count = Arc::clone(&asked);
        h.app.picker = Picker::new(move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let rx = rx.clone();
            Box::pin(async move { rx.recv_async().await.ok().flatten() })
        });
        let ctx = h.ctx.clone();
        h.app.act(&ctx, Action::File(FileJob::ImportPresets));
        h.app.act(&ctx, Action::File(FileJob::OpenProject));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            h.app.view.note.as_deref(),
            Some("A file dialog is already open")
        );
        tx.send(None).unwrap();
        until_filed(&mut h);
        assert!(h.app.config == Config::default());

        h.app.act(&ctx, Action::File(FileJob::ExportDocument));
        assert_eq!(h.app.view.note.as_deref(), Some("No server selected"));
        h.app.act(&ctx, Action::File(FileJob::ExportPresets));
        assert_eq!(h.app.view.note.as_deref(), Some("No preset to export"));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!h.app.view.file_busy);
    }

    /// PRD 9.11: the File menu is the one place a file is written. The window draws it beside
    /// Theme and About, its items open their dialogs, and no tab or pane draws an export button
    /// of its own. The keys save and open a project.
    #[test]
    fn the_file_menu_is_the_one_place_files_are_written() {
        let dir = scratch("menu");
        let mut h = harness();
        let id = connected(&mut h, &flat_tree(3));
        h.frame(Vec::new());
        h.app.act(
            &h.ctx.clone(),
            Action::Send(
                SendReq {
                    server_id: id,
                    path: OscPath::parse("/p001").unwrap(),
                    signature: TypeSignature::parse("f").unwrap(),
                    args: vec![OscType::Float(0.25)],
                    readable: true,
                },
                SendMode::Final,
            ),
        );
        for tab in [Tab::Tree, Tab::Json, Tab::Traffic, Tab::Map] {
            h.app.view.tab = tab;
            h.frame(Vec::new());
            let texts = drawn_texts(&h.frame(Vec::new()));
            assert!(texts.iter().any(|t| t == "FILE"), "{tab:?}: {texts:?}");
            for gone in ["EXPORT", "EXPORT LIST", "SAVE"] {
                assert!(!texts.iter().any(|t| t == gone), "{tab:?}: {gone} drawn");
            }
            assert!(icon_drawn(&h, "json_save").is_none());
        }

        let path = dir.join("doc.json");
        let (picker, asked) = answering(path.clone());
        h.app.picker = picker;
        h.app.view.tab = Tab::Tree;
        let out = h.frame(Vec::new());
        click(&mut h, place(&out, "FILE"), egui::PointerButton::Primary);
        let out = h.frame(Vec::new());
        let texts = drawn_texts(&out);
        for item in ["Save Project…", "Open Project…", "Export", "Import"] {
            assert!(texts.iter().any(|t| t == item), "{item} in {texts:?}");
        }
        // Export, then Document: the document of the selected server, as received.
        click(&mut h, place(&out, "Export"), egui::PointerButton::Primary);
        let out = h.frame(Vec::new());
        click(
            &mut h,
            place(&out, "Document…"),
            egui::PointerButton::Primary,
        );
        until_filed(&mut h);
        assert_eq!(asked.lock().unwrap().len(), 1, "{:?}", h.app.view.note);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), flat_tree(3));

        // Command S saves the project.
        let project_path = dir.join("p.oscqi");
        h.app.picker = answering(project_path.clone()).0;
        h.frame(vec![egui::Event::Key {
            key: Key::S,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }]);
        until_filed(&mut h);
        assert!(Project::parse(&std::fs::read(&project_path).unwrap()).is_ok());

        // The macOS menu bar's items arrive as requests between frames.
        let list_path = dir.join("servers.json");
        h.app.picker = answering(list_path.clone()).0;
        request_file(&h.ctx, FileJob::ExportServers);
        h.frame(Vec::new());
        until_filed(&mut h);
        assert!(
            std::fs::read_to_string(&list_path)
                .unwrap()
                .contains(project::SERVERS_FORMAT)
        );
        remove_scratch(h, &dir);
    }

    /// PRD 9.8: nodes pinned from the tree are listed in their own panel, whatever the tree
    /// shows, are listened to, and are kept per server in the config.
    #[test]
    fn pinned_nodes_stay_in_their_panel_and_persist_per_server() {
        let mut h = harness();
        let id = connected(&mut h, &flat_tree(30));
        h.frame(Vec::new());
        let ctx = h.ctx.clone();
        for path in ["/p025", "/g/x"] {
            h.app.act(&ctx, Action::TogglePin(path.into()));
        }
        let key = h.app.state.entry(id).unwrap().key();
        assert_eq!(h.app.config.pinned_paths[&key], ["/p025", "/g/x"]);

        // Another tab, and a tree rooted elsewhere: the pinned panel still shows both.
        h.app.view.tab = Tab::Traffic;
        h.app.view.prefix = "/g".into();
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        for path in ["/p025", "/g/x"] {
            assert!(
                texts.iter().any(|t| t == path),
                "{path} in the panel: {texts:?}"
            );
        }
        let (listen, _) = listen_commands(&h.sent());
        assert!(
            listen.contains(&"/p025".to_owned()) && listen.contains(&"/g/x".to_owned()),
            "pinned methods are listened to: {listen:?}"
        );

        let saved: Config = serde_json::from_slice(&h.app.config.to_bytes()).unwrap();
        assert_eq!(saved.pinned_paths[&key], ["/p025", "/g/x"]);

        h.app.act(&ctx, Action::TogglePin("/p025".into()));
        h.app.act(&ctx, Action::TogglePin("/g/x".into()));
        assert!(!h.app.config.pinned_paths.contains_key(&key), "none left");
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(!texts.iter().any(|t| t == "/p025"));
    }

    /// PRD 9.9: capture then recall on the same server sends every captured value as one block;
    /// captured with pins, only the pinned ones; recalled on another server, what matches is
    /// sent and the rest is counted, without blocking. Slots are kept in the config.
    #[test]
    fn a_preset_is_captured_and_recalled_here_and_on_another_server() {
        let mut h = harness();
        let ctx = h.ctx.clone();
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "gain":{"FULL_PATH":"/gain","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "name":{"FULL_PATH":"/name","TYPE":"s","ACCESS":3,"VALUE":["kick"]},
            "mute":{"FULL_PATH":"/mute","TYPE":"T","ACCESS":3,"VALUE":[false]},
            "meter":{"FULL_PATH":"/meter","TYPE":"f","ACCESS":1,"VALUE":[0.1]}}}"#;
        let a = controllable(&mut h, "127.0.0.1", 2345, "Max", doc);
        h.sent();
        h.app.act(&ctx, Action::Capture(3));
        let preset = h.app.config.presets[&3].clone();
        assert_eq!(preset.server, "127.0.0.1:2345");
        assert_eq!(preset.values.len(), 3, "the writable methods, not /meter");

        h.app.act(&ctx, Action::Recall(3));
        let blocks: Vec<(String, Vec<String>)> = h
            .sent()
            .into_iter()
            .filter_map(|c| match c {
                Command::SendBlock {
                    server_id,
                    label,
                    messages,
                } if server_id == a => Some((
                    label,
                    messages
                        .iter()
                        .map(|m| m.path.as_str().to_owned())
                        .collect(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            blocks,
            [(
                "preset 03".to_owned(),
                vec!["/gain".to_owned(), "/mute".to_owned(), "/name".to_owned()]
            )],
            "one block holding every value"
        );
        let t = h.app.state.entry(a).unwrap().tree.as_ref().unwrap();
        assert!(t.pending.contains_key("/gain"), "shown as sent until read");

        // With a pin, the capture takes only the pinned node.
        h.app.act(&ctx, Action::TogglePin("/name".into()));
        h.app.act(&ctx, Action::Capture(4));
        assert_eq!(h.app.config.presets[&4].values.len(), 1);

        // Another server: /gain matches, /name has another type, /mute does not exist.
        let other = r#"{"FULL_PATH":"/","CONTENTS":{
            "gain":{"FULL_PATH":"/gain","TYPE":"f","ACCESS":3},
            "name":{"FULL_PATH":"/name","TYPE":"i","ACCESS":3}}}"#;
        let b = controllable(&mut h, "10.0.0.9", 9000, "Helper", other);
        h.sent();
        h.app.act(&ctx, Action::Recall(3));
        let sent: Vec<Vec<String>> = h
            .sent()
            .into_iter()
            .filter_map(|c| match c {
                Command::SendBlock {
                    server_id,
                    messages,
                    ..
                } if server_id == b => Some(
                    messages
                        .iter()
                        .map(|m| m.path.as_str().to_owned())
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [vec!["/gain".to_owned()]]);
        let note = h.app.view.note.clone().unwrap();
        assert!(
            note.contains("1 sent") && note.contains("2 not found on this server"),
            "{note}"
        );
        assert!(note.contains("captured on Max"), "{note}");

        let saved: Config = serde_json::from_slice(&h.app.config.to_bytes()).unwrap();
        assert_eq!(
            saved.presets, h.app.config.presets,
            "slots kept in the config"
        );
    }

    /// Splits commands into listened and ignored paths, in order.
    fn listen_commands(cmds: &[Command]) -> (Vec<String>, Vec<String>) {
        let mut listen = Vec::new();
        let mut ignore = Vec::new();
        for c in cmds {
            match c {
                Command::Listen { path, .. } => listen.push(path.clone()),
                Command::Ignore { path, .. } => ignore.push(path.clone()),
                _ => {}
            }
        }
        (listen, ignore)
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    /// PRD 7.4: one `LISTEN` per visible or pinned method, none for containers, `IGNORE` when a
    /// method leaves, nothing sent while nothing changes, and all dropped with the connection.
    /// PRD 7.4: listens follow the rows on screen, so a reload that leaves the same rows on screen
    /// sends nothing: no `IGNORE` then `LISTEN` of every visible method. A reload of a subtree, of
    /// the root as after a WebSocket reopens, of the whole tree, and a value read, each with the
    /// document unchanged.
    #[test]
    fn a_reload_that_leaves_the_rows_on_screen_sends_no_listen_or_ignore() {
        let mut h = harness();
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "g":{"FULL_PATH":"/g","CONTENTS":{
                "x":{"FULL_PATH":"/g/x","TYPE":"f","ACCESS":3,"VALUE":[0.1]},
                "y":{"FULL_PATH":"/g/y","TYPE":"i","ACCESS":3,"VALUE":[2]}}}}}"#;
        let sub = r#"{"FULL_PATH":"/g","CONTENTS":{
            "x":{"FULL_PATH":"/g/x","TYPE":"f","ACCESS":3,"VALUE":[0.1]},
            "y":{"FULL_PATH":"/g/y","TYPE":"i","ACCESS":3,"VALUE":[2]}}}"#;
        let id = connected(&mut h, doc);
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::Toggle("/g".into()));
        for _ in 0..3 {
            h.frame(Vec::new());
        }
        let visible = sorted(h.app.view.visible_methods.clone());
        assert_eq!(visible, ["/a", "/g/x", "/g/y"]);
        h.sent();
        for event in [
            Event::SubtreeLoaded {
                server_id: id,
                path: "/g".into(),
                raw: Arc::from(sub),
                report: parse_document(sub.as_bytes()).unwrap(),
            },
            // The reload after a lost WebSocket reopens.
            Event::SubtreeLoaded {
                server_id: id,
                path: "/".into(),
                raw: Arc::from(doc),
                report: parse_document(doc.as_bytes()).unwrap(),
            },
            Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(doc),
                report: parse_document(doc.as_bytes()).unwrap(),
            },
            Event::ValueChanged {
                server_id: id,
                path: "/g/x".into(),
                value: AttributeReply::Value(serde_json::json!([0.2])),
            },
        ] {
            h.events.send(event).unwrap();
            for _ in 0..3 {
                h.frame(Vec::new());
            }
            assert_eq!(sorted(h.app.view.visible_methods.clone()), visible);
            let (listen, ignore) = listen_commands(&h.sent());
            assert!(
                listen.is_empty() && ignore.is_empty(),
                "listen {listen:?} ignore {ignore:?}"
            );
        }
    }

    #[test]
    fn listens_follow_the_visible_and_pinned_methods() {
        let mut config = Config::default();
        config.pinned_paths.insert(
            "127.0.0.1:2345".into(),
            vec!["/p399".into(), "/nope".into(), "/g".into()],
        );
        let mut h = harness_with(config);
        let id = connected(&mut h, &flat_tree(400));
        h.frame(Vec::new());
        h.frame(Vec::new());
        let (listen, ignore) = listen_commands(&h.sent());
        assert!(ignore.is_empty());
        let visible = h.app.view.visible_methods.clone();
        assert!(
            (10..100).contains(&visible.len()),
            "only the rows on screen: {}",
            visible.len()
        );
        assert!(!visible.contains(&"/p399".to_owned()));
        let mut expected = visible.clone();
        expected.push("/p399".into());
        assert_eq!(sorted(listen), sorted(expected.clone()));
        assert!(h.sent().is_empty(), "no command while nothing changes");
        h.frame(Vec::new());
        assert!(h.sent().is_empty(), "no command while nothing changes");

        h.app.view.selected_path = Some("/p300".into());
        h.app.view.scroll_to_selected = true;
        h.frame(Vec::new());
        h.frame(Vec::new());
        let (listen, ignore) = listen_commands(&h.sent());
        let now = h.app.view.visible_methods.clone();
        assert!(now.contains(&"/p300".to_owned()));
        assert_eq!(
            sorted(ignore),
            sorted(
                visible
                    .iter()
                    .filter(|p| !now.contains(p))
                    .cloned()
                    .collect()
            ),
            "every method that left"
        );
        assert_eq!(
            sorted(listen),
            sorted(
                now.iter()
                    .filter(|p| !visible.contains(p) && *p != "/p399")
                    .cloned()
                    .collect()
            ),
            "every method that came in, the pinned one already listened"
        );
        let entry = h.app.state.entry(id).unwrap();
        let mut all = now.clone();
        all.push("/p399".into());
        all.dedup();
        assert_eq!(
            sorted(entry.listening.iter().cloned().collect()),
            sorted(all)
        );

        h.events
            .send(Event::TransportState {
                server_id: id,
                state: oscq_core::TransportState::Disconnected,
            })
            .unwrap();
        h.frame(Vec::new());
        assert!(
            h.sent().is_empty(),
            "the service drops them with the connection"
        );
        assert!(h.app.state.entry(id).unwrap().listening.is_empty());
    }

    fn count_causes(causes: &[String]) -> std::collections::BTreeMap<String, usize> {
        let mut counted: std::collections::BTreeMap<String, usize> = Default::default();
        for c in causes {
            let loc = c
                .split("/src/")
                .last()
                .unwrap_or_default()
                .trim()
                .to_owned();
            *counted.entry(loc).or_default() += 1;
        }
        counted
    }

    /// PRD 6.2: input wakes the window, then it goes back to sleep. The pointer moved onto a
    /// tree row, whose name has a tooltip, then near the scroll bar, each time left still: the
    /// frames egui asks for afterwards are bounded, none comes from this app's code, and once
    /// still nothing more is asked for.
    #[test]
    fn a_pointer_move_costs_a_bounded_number_of_frames_then_none() {
        let mut h = harness();
        connected(&mut h, &flat_tree(400));
        // Load and the scroll bar appearing, then rest.
        let (_, mut t, _) = h.frames_until_idle(0.0, &[]);
        for (place, x0, y) in [
            ("over a row name, with its tooltip", 260.0, 100.0),
            ("over a row, no tooltip", 300.0, 90.0),
            ("near the scroll bar", 1080.0, 300.0),
        ] {
            let path: Vec<egui::Pos2> =
                (0..6).map(|i| egui::pos2(x0 + 2.0 * i as f32, y)).collect();
            let (frames, end, causes) = h.frames_until_idle(t + 5.0, &path);
            println!(
                "POINTER {place}: {frames} frames for 6 moves, causes {:?}",
                count_causes(&causes)
            );
            // Only what input needs: egui's frame after input, the tooltip's delay, the tooltip
            // laid out then shown. No fade, no waiting for a perfectly still pointer.
            for c in &causes {
                assert!(
                    [
                        "context.rs:538",
                        "tooltip.rs:374",
                        "area.rs:554",
                        "area.rs:686"
                    ]
                    .iter()
                    .any(|allowed| c.contains(allowed)),
                    "{place}: frame asked for by {c}"
                );
            }
            let out = h.frame_at(end + 1.0 / 60.0, Vec::new());
            assert_eq!(idle_delay(&out), Duration::MAX, "still and idle");
            assert!(frames <= MOVE_FRAMES, "{place}: {frames} frames");
            t = end;
        }
    }

    /// Frames for six pointer moves and the stillness after them: one per move, egui's frame
    /// after the last input, and a tooltip waited for then laid out and shown. Measured 8 away
    /// from tooltips and 12 on a row name; 14 and 28 before `calm_style`.
    const MOVE_FRAMES: usize = 12;

    /// PRD 9.6: no WebSocket, a WebSocket accepted and silent, and a WebSocket that notifies are
    /// three states the window tells apart, and only the last one is called live.
    #[test]
    fn no_websocket_silent_websocket_and_notifying_websocket_are_told_apart() {
        let mut h = harness();
        let id = connected(&mut h, &flat_tree(3));
        let mut seen = Vec::new();
        for state in [
            None,
            Some(oscq_core::TransportState::WebSocketOpen),
            Some(oscq_core::TransportState::WebSocketLive),
        ] {
            if let Some(state) = state {
                h.events
                    .send(Event::TransportState {
                        server_id: id,
                        state,
                    })
                    .unwrap();
            }
            h.frame(Vec::new());
            let e = h.app.state.entry(id).unwrap();
            let (text, warning) = values_text(e).unwrap();
            assert!(!warning);
            let dark = h.ctx.style_of(egui::Theme::Dark).visuals.clone();
            seen.push((e.ws.clone(), text, conn_text(e), dot_colour(&dark, e)));
        }
        let [absent, open, live] = &seen[..] else {
            panic!()
        };
        assert_eq!(absent.0, WsState::Absent);
        assert_eq!(absent.1, "values on refresh only");
        assert_eq!(absent.2, "connected over HTTP");
        assert_eq!(open.0, WsState::Open);
        assert_eq!(
            open.1,
            "WebSocket connected, no update received yet: values on refresh only"
        );
        assert_eq!(open.2, "connected, WebSocket open, nothing received yet");
        assert_eq!(live.0, WsState::Live);
        assert_eq!(live.1, "values live over the WebSocket");
        assert_eq!(live.2, "connected, WebSocket live");
        for (a, b) in [(absent, open), (open, live), (absent, live)] {
            assert!(a.1 != b.1 && a.2 != b.2 && a.3 != b.3, "{a:?} {b:?}");
        }
        assert!(
            !absent.1.contains("live") && !open.1.contains("live") && !open.2.contains("live"),
            "only a notifying socket is called live"
        );
    }

    /// A value the server pushes replaces what is shown, and the status says where values come
    /// from.
    #[test]
    fn a_pushed_value_is_shown_as_read() {
        let mut h = harness();
        let id = connected(&mut h, &flat_tree(3));
        h.frame(Vec::new());
        for state in [
            oscq_core::TransportState::WebSocketLive,
            oscq_core::TransportState::WebSocketLost {
                retry_in: Duration::from_millis(500),
                reason: "closed by the server".into(),
            },
            oscq_core::TransportState::WebSocketLive,
        ] {
            h.events
                .send(Event::TransportState {
                    server_id: id,
                    state,
                })
                .unwrap();
        }
        h.events
            .send(Event::ValueChanged {
                server_id: id,
                path: "/p001".into(),
                value: AttributeReply::Value(serde_json::json!([0.75])),
            })
            .unwrap();
        h.frame(Vec::new());
        let e = h.app.state.entry(id).unwrap();
        assert_eq!(e.ws, WsState::Live);
        assert_eq!(conn_text(e), "connected, WebSocket live");
        let t = e.tree.as_ref().unwrap();
        let node = t.node("/p001").unwrap();
        assert_eq!(shown_value(t, node, true), Shown::Read("0.750".into()));
    }

    /// The window on the real network service, connected to a synthetic server publishing the
    /// 5000 node document over HTTP and WebSocket, with OSC received on `osc`.
    fn live_harness(
        config: impl FnOnce(&str) -> Config,
        extra: Vec<(String, crate::synthetic::Reply)>,
    ) -> (
        Harness,
        crate::synthetic::SyntheticServer,
        crate::synthetic::OscReceiver,
    ) {
        use crate::synthetic::{OscReceiver, SyntheticServer, borrowed, large_routes};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let osc = rt.block_on(OscReceiver::bind("127.0.0.1:0")).unwrap();
        let mut routes = large_routes(5000, osc.port());
        routes.extend(extra);
        let server = rt
            .block_on(SyntheticServer::start_ws("127.0.0.1:0", borrowed(&routes)))
            .unwrap();
        let (ev_tx, ev_rx) = flume::unbounded();
        let commands = oscq_core::service::spawn(rt.handle(), ev_tx, Arc::new(|| {}));
        let ctx = egui::Context::default();
        let app = InspectorApp::with_backend(
            &ctx,
            Backend {
                commands,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            config(&format!("127.0.0.1:{}", server.addr.port())),
            None,
        );
        let mut h = Harness {
            ctx,
            app,
            commands: flume::unbounded().1,
            events: flume::unbounded().0,
            _rt: rt,
            size: egui::vec2(1100.0, 700.0),
        };
        wait_for(&mut h, "connected and live", |a| {
            a.state.selected_entry().is_some_and(|e| {
                e.tree.is_some() && matches!(e.destination, Some(Ok(_))) && e.ws == WsState::Open
            })
        });
        (h, server, osc)
    }

    fn wait_for(h: &mut Harness, what: &str, done: impl Fn(&InspectorApp) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(&h.app) {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            h.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// PRD 9.6, as met with Max 9: the restored server is connected at launch before it serves,
    /// the attempt fails, a later one succeeds. The status bar then shows the connection, not the
    /// superseded failure. Real service, synthetic server started on the refused port.
    #[test]
    fn a_failed_connection_is_not_shown_once_a_new_one_succeeds() {
        use crate::synthetic::{SyntheticServer, borrowed, held_port, large_routes};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // The port held from the start, bound and not listening: the launch is refused, no other
        // process takes it meanwhile, and the server listens on that same socket later. No port
        // is assumed free at any moment.
        let (socket, port) = held_port();
        let key = format!("127.0.0.1:{port}");
        let (ev_tx, ev_rx) = flume::unbounded();
        let commands = oscq_core::service::spawn(rt.handle(), ev_tx, Arc::new(|| {}));
        let ctx = egui::Context::default();
        let app = InspectorApp::with_backend(
            &ctx,
            Backend {
                commands,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            Config {
                manual_entries: vec![key.clone()],
                last_selected: Some(key.clone()),
                ..Config::default()
            },
            None,
        );
        let mut h = Harness {
            ctx,
            app,
            commands: flume::unbounded().1,
            events: flume::unbounded().0,
            _rt: rt,
            size: egui::vec2(1100.0, 700.0),
        };
        wait_for(&mut h, "the launch attempt to fail", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| matches!(e.conn, ConnState::Failed(_)))
        });
        let e = h.app.state.selected_entry().unwrap();
        let text = conn_text(e);
        // The server unreachable, as the system answers a port held and not listening: refused
        // on Linux and Windows, no answer within the timeout on macOS (PITFALLS.md). Either is
        // a connection that failed; an answer of the server would be neither.
        assert!(
            text.starts_with("error: could not connect to ")
                || (text.starts_with("error: no answer from ")
                    && text.ends_with("within the timeout")),
            "{text}"
        );
        assert_eq!(
            error_text(e),
            None,
            "the failure is said once, by the connection"
        );
        assert!(e.last_error.is_some());

        let routes = large_routes(10, 9);
        let _server = h
            ._rt
            .block_on(SyntheticServer::start_ws_on(socket, borrowed(&routes)))
            .unwrap();
        let id = h.app.state.selected.unwrap();
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        wait_for(&mut h, "connected with its WebSocket open", |a| {
            a.state.selected_entry().is_some_and(|e| {
                e.conn == ConnState::Connected && e.tree.is_some() && e.ws == WsState::Open
            })
        });
        h.frame(Vec::new());
        let e = h.app.state.selected_entry().unwrap();
        assert_eq!(error_text(e), None, "the superseded failure is gone");
        assert_eq!(e.last_error, None);
    }

    /// Every text the frame drew.
    fn drawn_texts(out: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, texts)),
                egui::Shape::Text(t) => texts.push(t.galley.text().to_owned()),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    /// Every text the frame drew, with its layout rectangle on screen and the clip it was drawn in.
    fn drawn_text_rects(out: &egui::FullOutput) -> Vec<(String, egui::Rect, egui::Rect)> {
        fn walk(
            shape: &egui::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, clip, out)),
                egui::Shape::Text(t) => out.push((
                    t.galley.text().to_owned(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                    clip,
                )),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut texts);
        }
        texts
    }

    /// What the frame shows of each text: the characters of the glyphs laid out, an elided
    /// text's ellipsis included, not the text it was given, which `Galley::text` returns whole.
    /// With where it was drawn and its clip.
    fn shown_texts(out: &egui::FullOutput) -> Vec<(String, egui::Rect, egui::Rect)> {
        fn walk(
            shape: &egui::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, clip, out)),
                egui::Shape::Text(t) => {
                    let shown: String = t
                        .galley
                        .rows
                        .iter()
                        .flat_map(|r| r.glyphs.iter().map(|g| g.chr))
                        .collect();
                    out.push((shown, t.galley.rect.translate(t.pos.to_vec2()), clip));
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut texts);
        }
        texts
    }

    /// A click at the centre of `rect`: pointer moved there, pressed, released.
    fn click(h: &mut Harness, rect: egui::Rect, button: egui::PointerButton) {
        let p = rect.center();
        h.frame(vec![egui::Event::PointerMoved(p)]);
        for pressed in [true, false] {
            h.frame(vec![egui::Event::PointerButton {
                pos: p,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            }]);
        }
        h.frame(vec![egui::Event::PointerGone]);
    }

    /// The place of the only drawn text equal to `text`.
    fn place(out: &egui::FullOutput, text: &str) -> egui::Rect {
        let found: Vec<_> = drawn_text_rects(out)
            .into_iter()
            .filter(|(t, _, _)| t == text)
            .collect();
        assert_eq!(found.len(), 1, "{text:?} drawn once");
        found[0].1
    }

    /// The place of the icon button whose salt is `salt`, read back from the context by the id
    /// `glyph::id_of` gives it. An icon button carries no text, so this is how a test finds it:
    /// "refresh", "json_copy", `format!("unpin {path}")`, and so on.
    fn icon_place(h: &Harness, salt: &str) -> egui::Rect {
        icon_drawn(h, salt).unwrap_or_else(|| panic!("no icon button {salt:?} this frame"))
    }

    /// The place of the icon button whose salt is `salt`, or `None` when the frame drew none.
    fn icon_drawn(h: &Harness, salt: &str) -> Option<egui::Rect> {
        h.ctx
            .read_response(glyph::id_of(salt))
            .map(|r| r.interact_rect)
    }

    /// The bounding rectangle of every stroke painted inside `rect`, with its clip: what an icon
    /// button actually drew. An icon is line segments and open paths, never text, so a button
    /// that painted nothing comes back empty however much of its frame is on screen.
    fn strokes_inside(out: &egui::FullOutput, rect: egui::Rect) -> Vec<(egui::Rect, egui::Rect)> {
        fn walk(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<(egui::Rect, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, out)),
                egui::Shape::LineSegment { points, .. } => {
                    out.push((egui::Rect::from_points(points), clip));
                }
                egui::Shape::Path(p) => {
                    out.push((egui::Rect::from_points(&p.points), clip));
                }
                _ => {}
            }
        }
        let mut all = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut all);
        }
        // Half a pixel of slack: a stroke is centred on its line and spills by its own width.
        all.retain(|(r, _)| rect.expand(glyph::WEIGHT).contains_rect(*r));
        all
    }

    /// On a wide window, 1060 points or more, under the default width of 1100, the side panes keep
    /// their width, the centre takes the rest, and the toolbar holds on one line: the four tabs,
    /// Refresh, Writable, the filter and the root fields side by side, frame after frame.
    #[test]
    fn the_toolbar_holds_one_line_on_a_wide_window() {
        // Since the visual refresh the tabs are capitals in a segmented bar and Refresh is an
        // icon with no text, so it is placed by its id and the rest by their drawn text.
        const CONTROLS: [&str; 7] = [
            "TREE",
            "JSON",
            "TRAFFIC",
            "MAP",
            "WRITABLE",
            "filter  /",
            "root at path",
        ];
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        for width in [1060.0, 1100.0, 1440.0, 1800.0, 2560.0, 3840.0] {
            let mut h = harness();
            controllable(&mut h, "127.0.0.1", 2345, "S", doc);
            h.app
                .config
                .pinned_paths
                .insert("127.0.0.1:2345".into(), vec!["/a".into()]);
            let size = egui::vec2(width, 900.0);
            let mut out = h.frame_sized(size, Vec::new());
            for _ in 0..50 {
                out = h.frame_sized(size, Vec::new());
            }
            for (pane, expected) in [("servers", 56.0 * GRID), ("work", style::WORK_DEFAULT)] {
                let w = egui::PanelState::load(&h.ctx, egui::Id::new(pane))
                    .unwrap()
                    .outer_rect
                    .width();
                assert!(
                    (w - expected).abs() < 0.5,
                    "the {pane} pane {w} px wide, not {expected}, window {width}"
                );
            }
            let mut rows: Vec<f32> = CONTROLS.iter().map(|c| place(&out, c).center().y).collect();
            rows.push(icon_place(&h, "refresh").center().y);
            let (top, bottom) = rows
                .iter()
                .fold((f32::MAX, f32::MIN), |(a, b), y| (a.min(*y), b.max(*y)));
            assert!(
                bottom - top < ROW_H / 2.0,
                "the toolbar on more than one line at {width}: {:?}",
                CONTROLS.iter().zip(&rows).collect::<Vec<_>>()
            );
        }
    }

    /// A window of 900 points, a Retina screen's 1800 pixels: the centre holds the tabs and
    /// Refresh on one line and the two fields together on the next, never three lines.
    #[test]
    fn at_900_points_the_toolbar_takes_two_lines_the_fields_together() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        controllable(&mut h, "127.0.0.1", 2345, "S", doc);
        let size = egui::vec2(900.0, 700.0);
        h.frame_sized(size, Vec::new());
        let out = h.frame_sized(size, Vec::new());
        let y = |c: &str| place(&out, c).center().y;
        for c in ["JSON", "TRAFFIC", "MAP"] {
            assert!((y(c) - y("TREE")).abs() < 2.0, "{c} beside TREE");
        }
        assert!(
            (icon_place(&h, "refresh").center().y - y("TREE")).abs() < 2.0,
            "Refresh, an icon since the visual refresh, beside TREE"
        );
        assert!(
            (y("filter  /") - y("root at path")).abs() < 2.0,
            "the two fields on one line"
        );
        assert!(
            y("filter  /") - y("TREE") < 1.5 * ROW_H,
            "the fields on the line right after the tabs"
        );
    }

    /// In filter mode a hit shows its name first, then the containers nearest to it: two hits of
    /// one name under long common containers, told apart only by their parents, stay distinct on
    /// screen, each label whole inside its clip.
    #[test]
    fn filter_hits_of_one_name_in_different_containers_stay_distinct() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"vdmx":{"FULL_PATH":"/vdmx","CONTENTS":{
            "layers":{"FULL_PATH":"/vdmx/layers","CONTENTS":{
            "layer_one":{"FULL_PATH":"/vdmx/layers/layer_one","CONTENTS":{
            "effects":{"FULL_PATH":"/vdmx/layers/layer_one/effects","CONTENTS":{
            "fader":{"FULL_PATH":"/vdmx/layers/layer_one/effects/fader","CONTENTS":{
              "normalized":{"FULL_PATH":"/vdmx/layers/layer_one/effects/fader/normalized","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}},
            "gain":{"FULL_PATH":"/vdmx/layers/layer_one/effects/gain","CONTENTS":{
              "normalized":{"FULL_PATH":"/vdmx/layers/layer_one/effects/gain/normalized","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}
            }}}}}}}}}}"#;
        for width in [900.0, 1100.0, 1800.0] {
            let mut h = harness();
            controllable(&mut h, "127.0.0.1", 2345, "S", doc);
            // Not itself the start of a hit's label: the field's text is not taken for a hit.
            h.app.view.filter = "rmalized".into();
            let size = egui::vec2(width, 700.0);
            h.frame_sized(size, Vec::new());
            let out = h.frame_sized(size, Vec::new());
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let hits: Vec<_> = shown_texts(&out)
                .into_iter()
                .filter(|(t, _, _)| t.starts_with("normalized"))
                .collect();
            assert_eq!(hits.len(), 2, "two hits, named first, at {width}: {hits:?}");
            assert_ne!(
                hits[0].0, hits[1].0,
                "the two hits look the same on screen at {width}"
            );
            for (t, r, c) in &hits {
                assert!(
                    c.intersect(screen).expand(0.5).contains_rect(*r),
                    "{t:?} cut by its clip at {width}"
                );
            }
        }
    }

    /// When every hit carries its own name, as hits in one container do, no container path is
    /// shown: the name takes the whole column. The case of Max, where the hits of a parameter
    /// showed three different cuts of the same path.
    #[test]
    fn filter_hits_of_distinct_names_show_no_path() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"test":{"FULL_PATH":"/test","CONTENTS":{
            "param":{"FULL_PATH":"/test/param","CONTENTS":{
            "fader":{"FULL_PATH":"/test/param/fader","CONTENTS":{
              "normalized":{"FULL_PATH":"/test/param/fader/normalized","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
              "raw":{"FULL_PATH":"/test/param/fader/raw","TYPE":"f","ACCESS":3,"VALUE":[64.0]}}},
            "gain":{"FULL_PATH":"/test/param/gain","CONTENTS":{
              "level":{"FULL_PATH":"/test/param/gain/level","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}
            }}}}}}"#;
        for (filter, names) in [
            // Three hits, one container: name alone.
            ("fader/", vec!["normalized", "raw"]),
            // Two containers, names apart: name alone.
            ("l", vec!["normalized", "level"]),
        ] {
            let mut h = harness();
            controllable(&mut h, "127.0.0.1", 2345, "S", doc);
            h.app.view.filter = filter.into();
            h.frame(Vec::new());
            let shown: Vec<String> = shown_texts(&h.frame(Vec::new()))
                .into_iter()
                .map(|(t, _, _)| t)
                .collect();
            // Each hit's label is its name and nothing after it.
            for name in names {
                let labels: Vec<_> = shown.iter().filter(|t| t.starts_with(name)).collect();
                assert_eq!(
                    labels,
                    [name],
                    "filter {filter:?}: {name:?} shown alone, no path after it"
                );
            }
        }
    }

    /// Writable only: the tree hides the methods that cannot be written and the containers left
    /// with none, keeps a container whose children are not known, hides read only hits of the
    /// filter too, and the status bar counts what is hidden. The setting is kept in the config.
    #[test]
    fn writable_only_hides_read_only_nodes_and_says_how_many() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "normalized":{"FULL_PATH":"/normalized","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "longname":{"FULL_PATH":"/longname","TYPE":"s","ACCESS":1,"VALUE":["Fader"]},
            "exponent":{"FULL_PATH":"/exponent","TYPE":"f","ACCESS":1,"VALUE":[1.0]},
            "info":{"FULL_PATH":"/info","CONTENTS":{
              "min":{"FULL_PATH":"/info/min","TYPE":"f","ACCESS":1,"VALUE":[0.0]},
              "max":{"FULL_PATH":"/info/max","TYPE":"f","ACCESS":1,"VALUE":[1.0]}}},
            "later":{"FULL_PATH":"/later","CONTENTS":{}},
            "mixed":{"FULL_PATH":"/mixed","CONTENTS":{
              "gain":{"FULL_PATH":"/mixed/gain","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
              "type":{"FULL_PATH":"/mixed/type","TYPE":"s","ACCESS":1,"VALUE":["float"]}}}}}"#;
        let mut h = harness();
        controllable(&mut h, "127.0.0.1", 2345, "S", doc);
        let texts = drawn_texts(&h.frame(Vec::new()));
        for name in [
            "normalized",
            "longname",
            "exponent",
            "info",
            "later",
            "mixed",
        ] {
            assert!(texts.iter().any(|t| t == name), "{name} shown before");
        }
        let out = h.frame(Vec::new());
        click(
            &mut h,
            place(&out, "WRITABLE"),
            egui::PointerButton::Primary,
        );
        assert!(h.app.config.hide_read_only, "the toggle set");
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        for name in ["normalized", "later", "mixed"] {
            assert!(
                texts.iter().any(|t| t == name),
                "{name} still shown: {texts:?}"
            );
        }
        for name in ["longname", "exponent", "info"] {
            assert!(!texts.iter().any(|t| t == name), "{name} hidden: {texts:?}");
        }
        // longname, exponent, info, min, max, type.
        assert!(
            texts.iter().any(|t| t.contains("nodes, 6 hidden")),
            "the count in the status bar: {texts:?}"
        );
        // The filter hides them too.
        // Not the start of a label itself: the field's text is not taken for a hit.
        h.app.view.filter = "ongname".into();
        h.frame(Vec::new());
        let shown: Vec<String> = shown_texts(&h.frame(Vec::new()))
            .into_iter()
            .map(|(t, _, _)| t)
            .collect();
        assert!(
            !shown.iter().any(|t| t.starts_with("longname")),
            "no read only hit: {shown:?}"
        );
        // Kept in the config; an older config without the field reads as off.
        let saved: Config = serde_json::from_slice(&h.app.config.to_bytes()).unwrap();
        assert!(saved.hide_read_only);
        let older: Config = serde_json::from_str(r#"{"manual_entries":[]}"#).unwrap();
        assert!(!older.hide_read_only && !older.presets_open);
    }

    /// The preset section is folded until opened: its header only, no slot, and the pinned
    /// panel takes the room. Opened by its header, it shows the sixteen slots, and stays open in
    /// the config. Since the visual refresh the header is a chevron and the word PRESETS, and a
    /// slot carries its number alone, so the slots are counted by their numbers.
    #[test]
    fn the_preset_section_is_folded_until_opened() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        controllable(&mut h, "127.0.0.1", 2345, "S", doc);
        let out = h.frame(Vec::new());
        let slot_numbers = |out: &egui::FullOutput| {
            drawn_texts(out)
                .into_iter()
                .filter(|t| {
                    t.len() == 2
                        && t.parse::<usize>()
                            .is_ok_and(|n| (1..=presets::SLOTS).contains(&n))
                })
                .count()
        };
        assert!(!h.app.config.presets_open, "folded by default");
        assert_eq!(slot_numbers(&out), 0, "no slot while folded");
        assert!(
            drawn_texts(&out).iter().any(|t| t == "PRESETS"),
            "the header is there while folded"
        );
        click(&mut h, place(&out, "PRESETS"), egui::PointerButton::Primary);
        assert!(h.app.config.presets_open, "opened by its header");
        let out = h.frame(Vec::new());
        assert_eq!(slot_numbers(&out), presets::SLOTS);
        // The chevron turns down when the section is open: the strokes of the icon move.
        let folded_chevron = icon_place(&h, "presets_fold");
        assert!(
            !strokes_inside(&out, folded_chevron).is_empty(),
            "the chevron of the header drawn inside {folded_chevron:?}"
        );
        let saved: Config = serde_json::from_slice(&h.app.config.to_bytes()).unwrap();
        assert!(saved.presets_open, "kept open in the config");
    }

    /// WCAG contrast of two colours, the first blended onto `ground` when translucent.
    fn contrast(c: Color32, ground: Color32) -> f32 {
        fn lum(c: Color32) -> f32 {
            let f = |v: u8| {
                let v = v as f32 / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
        }
        let [r, g, b, a] = c.to_srgba_unmultiplied();
        let a = a as f32 / 255.0;
        let mix = |x: u8, y: u8| (x as f32 * a + y as f32 * (1.0 - a)).round() as u8;
        let c = Color32::from_rgb(mix(r, ground.r()), mix(g, ground.g()), mix(b, ground.b()));
        let (l1, l2) = (lum(c), lum(ground));
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    /// The light theme reads as the dark one does: each control stands out from the panel at
    /// least as much, text and weak text at least as much, a control's text on its own ground at
    /// least as much. Since the human's decision of 2026-11-17 the dark theme is this
    /// repository's own, not egui's: both themes come from one palette through
    /// `style::visuals_of`, so the comparison is between two deliberate themes.
    #[test]
    fn the_light_theme_contrasts_as_the_dark_one_does() {
        let h = harness();
        let dark = h.ctx.style_of(egui::Theme::Dark).visuals.clone();
        let light = h.ctx.style_of(egui::Theme::Light).visuals.clone();
        assert_eq!(
            dark,
            style::visuals_of(&style::DARK, true),
            "the dark theme is the one built from the dark palette"
        );
        assert_eq!(
            light,
            style::visuals_of(&style::LIGHT, false),
            "the light theme is the one built from the light palette"
        );
        // A button or field at rest: its ground, or its edge when it has one.
        fn edge(v: &egui::Visuals) -> f32 {
            let w = &v.widgets.inactive;
            let ground = contrast(w.weak_bg_fill, v.panel_fill);
            if w.bg_stroke.width > 0.0 {
                ground.max(contrast(w.bg_stroke.color, v.panel_fill))
            } else {
                ground
            }
        }
        type Measure = fn(&egui::Visuals) -> f32;
        let measures: [(&str, Measure); 5] = [
            ("a button or field against the panel", edge),
            ("a slider rail against the panel", |v| {
                contrast(v.widgets.inactive.bg_fill, v.panel_fill)
            }),
            ("text against the panel", |v| {
                contrast(v.text_color(), v.panel_fill)
            }),
            ("weak text against the panel", |v| {
                contrast(v.weak_text_color(), v.panel_fill)
            }),
            ("a control's text on its ground", |v| {
                contrast(
                    v.widgets.inactive.fg_stroke.color,
                    v.widgets.inactive.weak_bg_fill,
                )
            }),
        ];
        for (what, measure) in measures {
            let (d, l) = (measure(&dark), measure(&light));
            println!("CONTRAST {what}: dark {d:.2}, light {l:.2}");
            assert!(l >= d, "{what}: light {l:.2} below dark {d:.2}");
        }
        assert!(contrast(light.text_color(), light.panel_fill) >= 4.5);
    }

    /// Nothing a preset slot draws ever leaves the slot's own square, at any window width down
    /// to the 640 px minimum, at rest and under the pointer, empty and holding values. Seen on
    /// screen on 2026-11-17: an empty slot hovered drew the word CAPTURE, 44 points of text in a
    /// 40 point square, and the window showed "CAPTURI".
    ///
    /// Since 2026-11-19 a filled slot carries two more lines, its count and the server it was
    /// captured on, and a server names itself: the name here is longer than any square, so the
    /// cut that keeps it inside is what is measured and not the luck of a short name.
    #[test]
    fn a_preset_slot_draws_nothing_outside_its_own_square() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        for width in [640.0, 720.0, 900.0, 1100.0, 1440.0, 1920.0] {
            for filled in [false, true] {
                let mut h = harness();
                controllable(
                    &mut h,
                    "127.0.0.1",
                    2345,
                    "a server whose declared name is far wider than the square",
                    doc,
                );
                h.app.config.presets_open = true;
                let size = egui::vec2(width, 700.0);
                h.frame_sized(size, Vec::new());
                if filled {
                    h.app.act(&h.ctx.clone(), Action::Capture(1));
                }
                let out = h.frame_sized(size, Vec::new());
                assert_eq!(
                    h.app.config.presets.contains_key(&1),
                    filled,
                    "slot 01 holds values when it should"
                );
                // Slot 01 at rest, and then with the pointer resting on it while shift is held,
                // which is what draws the glyph of the capture a click would make.
                let at_rest = place(&out, "01");
                let centre = if filled {
                    at_rest.center() + egui::vec2(0.0, 3.0 * GRID)
                } else {
                    at_rest.center()
                };
                let slot = egui::Rect::from_center_size(centre, egui::Vec2::splat(12.0 * GRID));
                let hovered = {
                    let p = slot.center();
                    h.frame_sized(size, vec![egui::Event::PointerMoved(p)]);
                    h.frame_sized(size, vec![egui::Event::ModifiersChanged(Modifiers::SHIFT)]);
                    h.frame_sized(
                        size,
                        vec![egui::Event::PointerMoved(p + egui::vec2(1.0, 0.0))],
                    )
                };
                for (what, frame) in [("at rest", &out), ("hovered", &hovered)] {
                    // Everything drawn whose centre falls in the slot belongs to the slot: its
                    // text, and the strokes of the glyph that replaces the number under the
                    // pointer. The two together, so a fix that swaps one for the other is covered.
                    let texts: Vec<(String, egui::Rect, egui::Rect)> = drawn_text_rects(frame)
                        .into_iter()
                        .filter(|(_, r, _)| slot.contains(r.center()))
                        .collect();
                    let strokes: Vec<(String, egui::Rect, egui::Rect)> =
                        strokes_inside(frame, slot.expand(2.0 * GRID))
                            .into_iter()
                            .filter(|(r, _)| slot.contains(r.center()))
                            .map(|(r, c)| ("a stroke".to_owned(), r, c))
                            .collect();
                    let drawn: Vec<(String, egui::Rect, egui::Rect)> =
                        texts.into_iter().chain(strokes).collect();
                    assert!(
                        !drawn.is_empty(),
                        "slot 01 drew nothing {what} at width {width}"
                    );
                    for (t, r, clip) in drawn {
                        assert!(
                            slot.expand(0.5).contains_rect(r),
                            "{t:?} is {:.1} points wide in a {} point slot, {what} at width \
                         {width}: {r:?} outside {slot:?}",
                            r.width(),
                            12.0 * GRID
                        );
                        assert!(
                            clip.expand(0.5).contains_rect(r),
                            "{t:?} cut by its clip {clip:?}, {what} at width {width}"
                        );
                    }
                }
                // Under the pointer with shift held, the slot really draws the glyph of what the
                // click would do, and not just nothing: its strokes, where its number was.
                let glyph_strokes = strokes_inside(&hovered, slot)
                    .into_iter()
                    .filter(|(r, _)| slot.contains(r.center()))
                    .count();
                assert!(
                    glyph_strokes >= 4,
                    "the capture glyph drawn in the slot under a shift held pointer at width \
                 {width}, filled {filled}: {glyph_strokes} strokes"
                );
            }
        }
    }

    /// Law 1 on the one claim the window makes about the network itself, in each of the four
    /// states it can be in. "None found" is a claim about the network, so it waits for something
    /// to have answered; a refusal and a silence are each said in their own words, with where to
    /// look.
    ///
    /// Seen twice on the human's Mac on 2026-11-18. First on the launch of 0.4.0 installed over
    /// 0.3.0: "Searching since 10:28, none found" while `dns-sd` listed a server at that very
    /// moment, macOS having refused every send of a build it had not been told about. Then on
    /// 0.4.1, which fixed the refusal and claimed the same thing again: the system takes those
    /// sends after the first seconds and drops the packets, and a send taken was read as a
    /// network reached.
    #[test]
    fn none_found_is_said_only_once_something_has_answered() {
        let refusal = "No route to host (os error 65)";
        let mut h = harness();

        // Before discovery has answered at all.
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            !texts.iter().any(|t| t.contains("none found")),
            "nothing is claimed before discovery has answered: {texts:?}"
        );

        // The system refuses: said in words, with where to allow it, and never "none found".
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Refused {
                reason: refusal.to_owned(),
            }))
            .unwrap();
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            texts
                .iter()
                .any(|t| t == "Waiting for permission to search the network."),
            "the refusal is said in words: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == WHERE_TO_ALLOW),
            "where to allow it is said: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("none found")),
            "nothing is claimed while the system refuses: {texts:?}"
        );

        // The system takes a query. It says nothing about the network, so neither does the
        // window: this is the state 0.4.1 drew as "none found".
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Asked))
            .unwrap();
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            !texts.iter().any(|t| t.contains("none found")),
            "a query the system took is not a network reached: {texts:?}"
        );

        // Queries keep going out with nothing answering: said as that, with where to look.
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Unanswered))
            .unwrap();
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("Searching since ") && t.ends_with("Nothing has answered.")),
            "the silence is said as a silence: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == WHERE_TO_CHECK),
            "where to look is said, without claiming the permission is the cause: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("none found")),
            "nothing is claimed while nothing has answered: {texts:?}"
        );

        // Something answers. Now, and only now, the window may speak of the network.
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Heard))
            .unwrap();
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            texts.iter().any(|t| t.contains("none found")),
            "once something has answered, none found is said: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t == "Waiting for permission to search the network."),
            "the waiting line goes when the waiting is over: {texts:?}"
        );
    }

    /// Every square of the size of a status dot the frame drew, as (centre, fill, stroke); a
    /// stroke of no width counts as no stroke.
    fn drawn_dots(out: &egui::FullOutput) -> Vec<(egui::Pos2, Color32, Color32)> {
        fn walk(shape: &egui::Shape, dots: &mut Vec<(egui::Pos2, Color32, Color32)>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, dots)),
                egui::Shape::Rect(r)
                    if (r.rect.width() - 2.0 * GRID).abs() < 0.5
                        && (r.rect.height() - 2.0 * GRID).abs() < 0.5 =>
                {
                    let stroke = if r.stroke.width > 0.0 {
                        r.stroke.color
                    } else {
                        Color32::TRANSPARENT
                    };
                    dots.push((r.rect.center(), r.fill, stroke));
                }
                _ => {}
            }
        }
        let mut dots = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut dots);
        }
        dots
    }

    /// The row of a server no longer advertised, on the human's Mac on 2026-11-18: withdrawn
    /// with `dns-sd`, still listed. It is listed on purpose, so that it can be selected and
    /// retried, and the pane says "stale: no longer advertised" on hover. What it must not do is
    /// read like a server that is pushing values: both were a filled square in the signal
    /// colour, which is one mark for two states (CLAUDE.md law 1). A row no longer advertised is
    /// drawn hollow.
    #[test]
    fn a_server_no_longer_advertised_is_not_drawn_as_a_live_one() {
        let mut h = harness();
        let s = server();
        h.events.send(Event::ServerFound(s.clone())).unwrap();
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        // The dot of its row: the square nearest to the left of its name, on its line.
        let dot_of = |out: &egui::FullOutput| {
            let name = drawn_text_rects(out)
                .into_iter()
                .find(|(t, _, _)| *t == s.name)
                .unwrap_or_else(|| panic!("the server is listed: {:?}", drawn_texts(out)))
                .1;
            drawn_dots(out)
                .into_iter()
                .filter(|(c, _, _)| {
                    c.x < name.min.x
                        && (c.y - name.center().y).abs() < ROW_H
                        && name.min.x - c.x < 6.0 * GRID
                })
                .min_by(|a, b| (name.min.x - a.0.x).total_cmp(&(name.min.x - b.0.x)))
                .unwrap_or_else(|| panic!("no square beside the name, at {name:?}"))
        };
        let (_, fill, stroke) = dot_of(&out);
        assert!(
            fill.a() > 0 && stroke.a() == 0,
            "a server still advertised is a filled square: fill {fill:?}, stroke {stroke:?}"
        );

        let mut gone = s.clone();
        gone.stale = true;
        h.events.send(Event::ServerStale(gone)).unwrap();
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        let (_, fill, stroke) = dot_of(&out);
        assert!(
            stroke.a() > 0 && fill.a() == 0,
            "a server no longer advertised is a hollow square: fill {fill:?}, stroke {stroke:?}"
        );
        assert_eq!(
            stroke,
            style::SIGNAL,
            "and it keeps the colour that says it wants the eye"
        );
    }

    /// What was heard wins over what was asked: a state about this machine's own sends never
    /// takes back an answer the network gave.
    #[test]
    fn an_answer_from_the_network_is_not_taken_back_by_a_later_refusal() {
        let mut h = harness();
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Refused {
                reason: "No route to host (os error 65)".to_owned(),
            }))
            .unwrap();
        h.frame(Vec::new());
        assert_eq!(
            h.app.state.local_network,
            crate::state::LocalNetwork::Refused("No route to host (os error 65)".to_owned())
        );
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Heard))
            .unwrap();
        h.frame(Vec::new());
        assert_eq!(h.app.state.local_network, crate::state::LocalNetwork::Heard);
        for state in [
            oscq_core::LocalNetwork::Refused {
                reason: "No route to host (os error 65)".to_owned(),
            },
            oscq_core::LocalNetwork::Unanswered,
            oscq_core::LocalNetwork::Asked,
        ] {
            h.events.send(Event::LocalNetwork(state)).unwrap();
            h.frame(Vec::new());
            assert_eq!(
                h.app.state.local_network,
                crate::state::LocalNetwork::Heard,
                "an answer stands, whatever this machine's sends do afterwards"
            );
        }
    }

    /// The visual system of 2026-11-17, in both themes: square corners everywhere, no shadow,
    /// borders of one hairline, one signal colour and no other colour, and a selection that
    /// inverts. A theme that rounds a corner, casts a shadow, thickens a border or brings in a
    /// second hue fails here.
    #[test]
    fn both_themes_are_square_flat_and_of_one_signal_colour() {
        let h = harness();
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let v = h.ctx.style_of(theme).visuals.clone();
            let p = style::palette(&v);
            assert_eq!(
                v.window_corner_radius,
                egui::CornerRadius::ZERO,
                "{theme:?}"
            );
            assert_eq!(v.menu_corner_radius, egui::CornerRadius::ZERO, "{theme:?}");
            assert_eq!(v.window_shadow, egui::epaint::Shadow::NONE, "{theme:?}");
            assert_eq!(v.popup_shadow, egui::epaint::Shadow::NONE, "{theme:?}");
            for (what, w) in [
                ("noninteractive", &v.widgets.noninteractive),
                ("inactive", &v.widgets.inactive),
                ("hovered", &v.widgets.hovered),
                ("active", &v.widgets.active),
                ("open", &v.widgets.open),
            ] {
                assert_eq!(
                    w.corner_radius,
                    egui::CornerRadius::ZERO,
                    "{theme:?} {what}: a square corner"
                );
                assert_eq!(
                    w.bg_stroke.width,
                    style::HAIRLINE,
                    "{theme:?} {what}: a border of one hairline"
                );
                assert_eq!(w.expansion, 0.0, "{theme:?} {what}: no expansion");
            }
            // The selection inverts: the ground takes the ink and the ink the ground.
            assert_eq!(v.selection.bg_fill, p.text, "{theme:?}");
            assert_eq!(v.selection.stroke.color, p.bg, "{theme:?}");
            // The slider is a 2 px track with a 2 px vertical thumb.
            assert_eq!(h.ctx.global_style().spacing.slider_rail_height, 2.0);
            let egui::style::HandleShape::Rect { aspect_ratio } = v.handle_shape else {
                panic!("{theme:?}: a square handle, not a circle");
            };
            // `Slider` makes the handle `2 * (radius * aspect_ratio, radius)` with a radius of
            // the row's height over 2.5, so this is a bar 2 points wide.
            let width = 2.0 * (ROW_H / 2.5) * aspect_ratio;
            assert!(
                (width - 2.0).abs() < 0.01,
                "{theme:?}: a thumb {width} points wide, not 2"
            );
            // One colour and no other: every colour of the theme is a grey, or the signal.
            let grey = |c: Color32| c.r() == c.g() && c.g() == c.b();
            let mut colours: Vec<(&str, Color32)> = vec![
                ("panel_fill", v.panel_fill),
                ("window_fill", v.window_fill),
                ("extreme_bg_color", v.extreme_bg_color),
                ("faint_bg_color", v.faint_bg_color),
                ("code_bg_color", v.code_bg_color),
                ("window_stroke", v.window_stroke.color),
                ("warn_fg_color", v.warn_fg_color),
                ("error_fg_color", v.error_fg_color),
                ("hyperlink_color", v.hyperlink_color),
                ("text_color", v.text_color()),
                ("weak_text_color", v.weak_text_color()),
                ("strong_text_color", v.strong_text_color()),
                ("selection", v.selection.bg_fill),
            ];
            for (what, w) in [
                ("noninteractive", &v.widgets.noninteractive),
                ("inactive", &v.widgets.inactive),
                ("hovered", &v.widgets.hovered),
                ("active", &v.widgets.active),
                ("open", &v.widgets.open),
            ] {
                colours.push((what, w.bg_fill));
                colours.push((what, w.weak_bg_fill));
                colours.push((what, w.bg_stroke.color));
                colours.push((what, w.fg_stroke.color));
            }
            for (what, c) in colours {
                assert!(
                    grey(c) || c == style::SIGNAL,
                    "{theme:?} {what}: {c:?} is neither a grey nor the signal colour"
                );
            }
        }
        // The signal colour is the one the brief names, and it is the same in both themes.
        assert_eq!(style::SIGNAL, Color32::from_rgb(0xFF, 0x7A, 0x1A));
    }

    /// Space Grotesk leads the proportional family and Space Mono the monospace one, with the
    /// fonts `epaint` ships kept behind them as the fallbacks that carry the glyphs `egui`
    /// itself draws. Both are bundled in the binary, so their license texts are required:
    /// `ci/check-licenses.sh` is what checks that, and this checks they are really in use.
    #[test]
    fn the_bundled_typefaces_lead_each_family() {
        let f = style::fonts();
        assert!(f.font_data.contains_key("SpaceGrotesk"));
        assert!(f.font_data.contains_key("SpaceMono"));
        for (family, first) in [
            (egui::FontFamily::Proportional, "SpaceGrotesk"),
            (egui::FontFamily::Monospace, "SpaceMono"),
        ] {
            let list = f.families.get(&family).unwrap();
            assert_eq!(list.first().map(String::as_str), Some(first), "{family:?}");
            for kept in [
                "Hack",
                "Ubuntu-Light",
                "NotoEmoji-Regular",
                "emoji-icon-font",
            ] {
                let default = egui::FontDefinitions::default();
                if default.families[&family].contains(&kept.to_owned()) {
                    assert!(
                        list.contains(&kept.to_owned()),
                        "{family:?} keeps {kept} as a fallback"
                    );
                }
            }
        }
        // The window really lays text out in them, and not in the fonts it fell back on before.
        // `epaint` offers no way to ask which face supplied a glyph, so the proof is the
        // metrics: Space Grotesk is about a tenth wider than Ubuntu-Light at one size, which a
        // laid out width shows. A family left empty, or a name misspelled, falls back to the
        // old font and the two widths come out equal.
        let mut h = harness();
        h.frame(Vec::new());
        let width = |ctx: &egui::Context, family: egui::FontFamily, size: f32| {
            ctx.fonts_mut(|f| {
                f.layout_no_wrap(
                    "name of 2 known servers: not matched".to_owned(),
                    egui::FontId::new(size, family),
                    Color32::WHITE,
                )
                .size()
                .x
            })
        };
        // The same context, with the fonts of `epaint` alone, for the comparison.
        let before = egui::Context::default();
        before.set_fonts(egui::FontDefinitions::default());
        before.begin_pass(egui::RawInput::default());
        for (family, size) in [
            (egui::FontFamily::Proportional, style::SMALL),
            (egui::FontFamily::Monospace, style::DATA),
        ] {
            let ours = width(&h.ctx, family.clone(), size);
            let theirs = width(&before, family.clone(), size);
            println!("FONT {family:?} at {size}: {ours:.1} px, epaint's own {theirs:.1} px");
            assert!(ours > 0.0 && theirs > 0.0, "{family:?} laid nothing out");
            assert_ne!(
                ours, theirs,
                "{family:?} is still laid out in epaint's own font"
            );
        }
        // Space Grotesk is the wider of the two, by about a tenth: the figure the map's box
        // width and the toolbar's widths were checked against.
        let ours = width(&h.ctx, egui::FontFamily::Proportional, style::SMALL);
        let theirs = width(&before, egui::FontFamily::Proportional, style::SMALL);
        assert!(
            ours > theirs * 1.05,
            "Space Grotesk wider than Ubuntu-Light: {ours:.1} against {theirs:.1}"
        );
    }

    /// The map's four kinds of edge keep four colours, and only one of them is the signal
    /// colour: a `CLIENTS` edge, a named client holding a WebSocket, is the live fact the map
    /// exists to show. A `SENDERS` edge, an ambiguous one and a stale reading are weaker facts
    /// and must not be drawn as that one (PRD 9.10, CLAUDE.md law 1). Each also has its own
    /// line, which the map's own tests check; this guards the colours.
    #[test]
    fn only_the_live_edge_of_the_map_carries_the_signal_colour() {
        let kinds = [
            ("CLIENTS", map::EDGE_CLIENT),
            ("SENDERS", map::EDGE_SENDER),
            ("ambiguous", map::EDGE_AMBIGUOUS),
            ("stale", map::EDGE_STALE),
        ];
        for (i, (one, a)) in kinds.iter().enumerate() {
            for (other, b) in kinds.iter().skip(i + 1) {
                assert_ne!(a, b, "the {one} edge and the {other} edge share a colour");
            }
        }
        assert_eq!(
            map::EDGE_CLIENT,
            style::SIGNAL,
            "the live edge is the signal"
        );
        for (what, c) in kinds.iter().skip(1) {
            assert_ne!(
                *c,
                style::SIGNAL,
                "the {what} edge must not carry the signal colour"
            );
            assert!(
                c.r() == c.g() && c.g() == c.b(),
                "the {what} edge is a grey: {c:?}"
            );
        }
    }

    /// The hairline that parts two pinned items takes no height of its own: it is painted on
    /// the row's own bottom edge, so the pitch of the rows is what it was before the visual
    /// refresh, `ROW_H` and the panel's own item spacing. A rule given height would add a point
    /// a row and put the virtualised list further out of step with its scroll.
    ///
    /// The pitch is `ROW_H + item_spacing.y`, 28 points, while the panel asks `show_rows` for
    /// rows of `ROW_H`, 24: that mismatch is older than this test, measured at 28 on d3df218
    /// too, and is recorded in PITFALLS.md rather than changed here. This test holds the pitch
    /// where it is, so the mismatch cannot grow unnoticed.
    #[test]
    fn the_pinned_rows_keep_one_row_height_each_hairline_and_all() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]},"b":{"FULL_PATH":"/b","TYPE":"f","ACCESS":3,"VALUE":[0.5]},"c":{"FULL_PATH":"/c","TYPE":"f","ACCESS":3,"VALUE":[0.5]},"d":{"FULL_PATH":"/d","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        controllable(&mut h, "127.0.0.1", 2345, "S", doc);
        h.app.config.pinned_paths.insert(
            "127.0.0.1:2345".into(),
            vec!["/a".into(), "/b".into(), "/c".into(), "/d".into()],
        );
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        // Each row is placed by the full path it carries for a name (PRD 9.8).
        let mut tops: Vec<f32> = ["/a", "/b", "/c", "/d"]
            .iter()
            .map(|p| place(&out, p).center().y)
            .collect();
        tops.sort_by(f32::total_cmp);
        let expected = ROW_H + h.ctx.global_style().spacing.item_spacing.y;
        for pair in tops.windows(2) {
            let pitch = pair[1] - pair[0];
            assert!(
                (pitch - expected).abs() < 0.01,
                "two pinned rows {pitch} points apart, not {expected}: a rule took height of \
                 its own"
            );
        }
        // And the hairline is really painted, on the bottom edge of each row.
        let subtle = style::DARK.subtle;
        let lines: Vec<f32> = horizontal_rules(&out, subtle);
        for top in &tops {
            let bottom = top + ROW_H / 2.0;
            assert!(
                lines.iter().any(|y| (y - bottom).abs() <= 1.0),
                "a hairline on the bottom edge of the row at {top}: {lines:?}"
            );
        }
    }

    /// Where the frame painted a horizontal 1 px rule of `colour`, by y.
    fn horizontal_rules(out: &egui::FullOutput, colour: Color32) -> Vec<f32> {
        fn walk(shape: &egui::Shape, colour: Color32, found: &mut Vec<f32>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, colour, found)),
                egui::Shape::LineSegment { points, stroke }
                    if stroke.color == colour
                        && (points[0].y - points[1].y).abs() < 0.01
                        && points[0].x != points[1].x =>
                {
                    found.push(points[0].y);
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        out.shapes
            .iter()
            .for_each(|c| walk(&c.shape, colour, &mut found));
        found
    }

    /// `startup` opens the view a launch asks for, so that the real binary tests and the
    /// screenshots need no hand to click with. Every word it takes is checked here: a tab name
    /// opens that tab, `about` opens the about box, and a word it does not know changes
    /// nothing. None of it reaches the config, which PRD 9.7 fixes the contents of.
    #[test]
    fn startup_opens_the_tab_and_the_about_box_it_is_asked_for() {
        for (word, tab) in [
            ("tree", Tab::Tree),
            ("json", Tab::Json),
            ("traffic", Tab::Traffic),
            ("map", Tab::Map),
        ] {
            let mut h = harness();
            // Away from the one asked for, so opening it is a real move for each word.
            h.app.view.tab = if tab == Tab::Tree {
                Tab::Map
            } else {
                Tab::Tree
            };
            h.app.startup(&h.ctx.clone(), word);
            assert_eq!(h.app.view.tab, tab, "startup {word:?}");
            let saved: Config = serde_json::from_slice(&h.app.config.to_bytes()).unwrap();
            assert_eq!(saved, Config::default(), "startup {word:?} kept nothing");
        }
        let mut h = harness();
        assert!(!h.app.view.about_open);
        h.app.startup(&h.ctx.clone(), "about");
        h.frame(Vec::new());
        assert!(h.app.view.about_open, "startup about opened the box");
        let mut h = harness();
        let before = h.app.view.tab;
        h.app.startup(&h.ctx.clone(), "nonsense,also-nonsense");
        assert_eq!(
            h.app.view.tab, before,
            "a word it does not know changes nothing"
        );
    }

    /// A pinned node is unpinned from the pinned panel by the button on its row, as from the
    /// tree by its menu; the context menu of the panel row unpins too.
    #[test]
    fn a_pinned_node_is_unpinned_from_its_panel() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]},"b":{"FULL_PATH":"/b","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        controllable(&mut h, "127.0.0.1", 2345, "S", doc);
        let key = "127.0.0.1:2345".to_owned();
        h.app
            .config
            .pinned_paths
            .insert(key.clone(), vec!["/a".into()]);
        let out = h.frame(Vec::new());
        // The unpin button is an icon since the visual refresh: found by its id, and its
        // strokes must be painted where it sits.
        let unpin = icon_place(&h, "unpin /a");
        assert!(
            !strokes_inside(&out, unpin).is_empty(),
            "the unpin icon drawn inside {unpin:?}"
        );
        click(&mut h, unpin, egui::PointerButton::Primary);
        assert!(
            !h.app.config.pinned_paths.contains_key(&key),
            "unpinned by its button"
        );
        // And by the menu of the row, the other way in.
        h.app
            .config
            .pinned_paths
            .insert(key.clone(), vec!["/b".into()]);
        let out = h.frame(Vec::new());
        let label = place(&out, "/b");
        click(&mut h, label, egui::PointerButton::Secondary);
        let out = h.frame(Vec::new());
        click(&mut h, place(&out, "Unpin"), egui::PointerButton::Primary);
        assert!(
            !h.app.config.pinned_paths.contains_key(&key),
            "unpinned by its menu"
        );
    }

    /// The gestures of a preset slot, and what a slot says without being pointed at.
    ///
    /// Since the human's decision of 2026-11-19 they are those of Max's `preset` object: a click
    /// recalls, a shift click captures into any slot, a shift and option click empties one, and
    /// none of the three asks for a confirmation. A click on a slot holding nothing recalls
    /// nothing and says what to press instead: it captured there until that day, which made one
    /// gesture mean two things. A filled slot carries how many values it holds and the server it
    /// was captured on, under its number. The line under the grid names the three gestures and
    /// the scope a capture would take, and the right click menu names them in words.
    #[test]
    fn preset_slots_take_the_gestures_of_a_preset_object_and_say_what_they_hold() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        controllable(&mut h, "127.0.0.1", 2345, "S", doc);
        h.app.config.presets_open = true;
        let out = h.frame(Vec::new());
        // Sixteen slots, four to a row, every one square and numbered.
        let numbers: Vec<(String, egui::Rect)> = drawn_text_rects(&out)
            .into_iter()
            .filter(|(t, _, _)| {
                t.len() == 2
                    && t.parse::<usize>()
                        .is_ok_and(|n| (1..=presets::SLOTS).contains(&n))
            })
            .map(|(t, r, _)| (t, r))
            .collect();
        assert_eq!(numbers.len(), presets::SLOTS, "sixteen slots: {numbers:?}");
        let rows: HashSet<i32> = numbers.iter().map(|(_, r)| r.center().y as i32).collect();
        assert_eq!(rows.len(), 4, "four rows of four: {rows:?}");
        let slot = |out: &egui::FullOutput, n: usize| place(out, &format!("{n:02}"));

        // `egui::InputState::modifiers`, which the slot reads, is moved by
        // `Event::ModifiersChanged` and by nothing else: `RawInput` carries no modifier field,
        // so a window system announces the keys going down before the click and up after it.
        let mod_click = |h: &mut Harness, at: egui::Rect, modifiers: Modifiers| {
            let p = at.center();
            h.frame(vec![egui::Event::PointerMoved(p)]);
            h.frame(vec![egui::Event::ModifiersChanged(modifiers)]);
            for pressed in [true, false] {
                h.frame(vec![egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers,
                }]);
            }
            h.frame(vec![egui::Event::ModifiersChanged(Modifiers::NONE)]);
            h.frame(vec![egui::Event::PointerGone]);
        };
        let shift_alt = Modifiers {
            shift: true,
            alt: true,
            ..Modifiers::NONE
        };

        // A plain click on a slot holding nothing captures nothing, and says what to press.
        h.app.view.note = None;
        click(&mut h, slot(&out, 1), egui::PointerButton::Primary);
        assert!(
            !h.app.config.presets.contains_key(&1),
            "a plain click on an empty slot stored nothing"
        );
        assert!(
            h.app
                .view
                .note
                .as_deref()
                .is_some_and(|n| n.starts_with("Slot 01 is empty") && n.contains("shift click")),
            "{:?}",
            h.app.view.note
        );

        // A shift click captures into it.
        let out = h.frame(Vec::new());
        mod_click(&mut h, slot(&out, 1), Modifiers::SHIFT);
        assert!(
            h.app.config.presets.contains_key(&1),
            "a shift click captured into the empty slot 01"
        );
        let out = h.frame(Vec::new());

        // Held and empty, told apart: the border of a full slot in the brightest ink, against
        // the dim border of an empty one.
        let dark = h.ctx.style_of(egui::Theme::Dark).visuals.clone();
        assert!(dark.dark_mode, "the harness draws the dark theme");
        let border_of = |out: &egui::FullOutput, at: egui::Rect| -> Vec<Color32> {
            fn walk(shape: &egui::Shape, at: egui::Rect, found: &mut Vec<Color32>) {
                match shape {
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, at, found)),
                    egui::Shape::Rect(r)
                        if r.stroke.width > 0.0 && r.rect.contains(at.center()) =>
                    {
                        found.push(r.stroke.color);
                    }
                    _ => {}
                }
            }
            let mut found = Vec::new();
            out.shapes
                .iter()
                .for_each(|c| walk(&c.shape, at, &mut found));
            found
        };
        assert!(
            border_of(&out, slot(&out, 1)).contains(&style::DARK.text),
            "the full slot 01 is bordered in the brightest ink"
        );
        assert!(
            border_of(&out, slot(&out, 2)).contains(&style::DARK.border),
            "the empty slot 02 keeps the default border"
        );

        // And what it holds is on the square itself: the count of values and the server, under
        // the number, inside the same square and nowhere else.
        let number = slot(&out, 1);
        let in_slot = |out: &egui::FullOutput, text: &str| {
            drawn_text_rects(out).into_iter().any(|(t, r, _)| {
                t == text
                    && (r.center().x - number.center().x).abs() < 2.0
                    && r.center().y > number.center().y
                    && r.center().y - number.center().y < 12.0 * GRID
            })
        };
        assert!(in_slot(&out, "1"), "slot 01 says it holds one value");
        assert!(in_slot(&out, "S"), "slot 01 says it was captured on S");
        assert!(
            !in_slot(&out, "0"),
            "the empty slots carry no count: {:?}",
            drawn_texts(&out)
        );

        let colour = |out: &egui::FullOutput, text: &str| {
            fn walk(shape: &egui::Shape, text: &str, out: &mut Vec<Color32>) {
                match shape {
                    egui::Shape::Vec(s) => s.iter().for_each(|s| walk(s, text, out)),
                    egui::Shape::Text(t) if t.galley.text() == text => {
                        let c = t.galley.job.sections[0].format.color;
                        out.push(if c == Color32::PLACEHOLDER {
                            t.fallback_color
                        } else {
                            c
                        });
                    }
                    _ => {}
                }
            }
            let mut found = Vec::new();
            out.shapes
                .iter()
                .for_each(|c| walk(&c.shape, text, &mut found));
            found[0]
        };
        assert_ne!(
            colour(&out, "01"),
            colour(&out, "02"),
            "a held number reads apart from an empty one"
        );

        // A plain click on a full slot recalls, and the slot then draws inverted.
        h.app.view.note = None;
        click(&mut h, slot(&out, 1), egui::PointerButton::Primary);
        assert!(
            h.app
                .view
                .note
                .as_deref()
                .is_some_and(|n| n.starts_with("Slot 01 recalled")),
            "{:?}",
            h.app.view.note
        );
        assert_eq!(h.app.view.preset_recalled, Some(1));
        let out = h.frame(Vec::new());
        assert_eq!(
            colour(&out, "01"),
            style::DARK.bg,
            "the slot last recalled is inverted, its number in the ground's colour"
        );

        // A shift click captures into a slot that already holds values, replacing what it
        // holds, with nothing to confirm.
        h.app.view.note = None;
        mod_click(&mut h, slot(&out, 1), Modifiers::SHIFT);
        assert!(
            h.app
                .view
                .note
                .as_deref()
                .is_some_and(|n| n.starts_with("Slot 01:") && n.contains("captured")),
            "a shift click on the full slot 01 captured into it, not recalled: {:?}",
            h.app.view.note
        );

        // A shift and option click empties it, and the mark of the slot last recalled goes with
        // what it marked.
        let out = h.frame(Vec::new());
        assert_eq!(h.app.view.preset_recalled, Some(1));
        mod_click(&mut h, slot(&out, 1), shift_alt);
        assert!(
            !h.app.config.presets.contains_key(&1),
            "a shift and option click emptied slot 01"
        );
        assert_eq!(
            h.app.view.preset_recalled, None,
            "an empty slot is not drawn as the one last recalled"
        );
        assert_eq!(h.app.view.note.as_deref(), Some("Slot 01 cleared"));

        // The line under the grid names the three gestures and the scope a capture would take.
        let out = h.frame(Vec::new());
        let line = drawn_texts(&out)
            .into_iter()
            .find(|t| t.starts_with("Click recalls."))
            .unwrap_or_else(|| panic!("no line of gestures: {:?}", drawn_texts(&out)));
        for word in ["Click recalls", "Shift click captures", "click clears"] {
            assert!(line.contains(word), "{word:?} named in {line:?}");
        }
        assert!(
            line.contains("every writable node"),
            "the scope with nothing pinned: {line:?}"
        );
        h.app
            .config
            .pinned_paths
            .insert("127.0.0.1:2345".into(), vec!["/a".into()]);
        let out = h.frame(Vec::new());
        let pinned = drawn_texts(&out)
            .into_iter()
            .find(|t| t.starts_with("Click recalls."))
            .unwrap_or_default();
        assert!(
            pinned.contains("the pinned nodes"),
            "the scope with nodes pinned: {pinned:?}"
        );

        // The right click menu names all three in words, for a pointer that holds no modifier.
        let out = h.frame(Vec::new());
        click(&mut h, slot(&out, 2), egui::PointerButton::Secondary);
        let texts = drawn_texts(&h.frame(Vec::new()));
        for action in ["Recall", "Capture", "Clear"] {
            assert!(
                texts.iter().any(|t| t == action),
                "{action} named in the menu: {texts:?}"
            );
        }
    }

    /// The toolbar of the centre never runs off screen or under a side pane: from the narrowest
    /// window up, with the side panes at their default width or dragged as wide as they go, each
    /// of its controls is drawn once, whole, inside its clip and inside the window. Refresh above
    /// all: with a server that never notifies, it is the only way to read a value again. The same
    /// for the sixteen preset slots, the unpin button, and every text along the bottom of the
    /// window: the theme and About under the server list, the status bar and its message.
    #[test]
    fn every_toolbar_control_stays_on_screen_whatever_the_width() {
        // Since the visual refresh the tabs are capitals in a segmented bar, Writable is
        // capitals too, and Refresh is an icon checked by its id below.
        const CONTROLS: [&str; 7] = [
            "filter  /",
            "root at path",
            "TREE",
            "JSON",
            "TRAFFIC",
            "MAP",
            "WRITABLE",
        ];
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        for width in [
            640.0, 720.0, 800.0, 960.0, 1100.0, 1440.0, 1920.0, 2560.0, 3840.0,
        ] {
            for dragged in [false, true] {
                let mut h = harness();
                controllable(&mut h, "127.0.0.1", 2345, "S", doc);
                h.app
                    .config
                    .pinned_paths
                    .insert("127.0.0.1:2345".into(), vec!["/a".into()]);
                h.app.view.note = Some("a note long enough to need the whole width ".repeat(4));
                h.app.config.presets_open = true;
                if dragged {
                    // Both side panes as a previous session left them, wider than any window.
                    for pane in ["servers", "work"] {
                        h.ctx.data_mut(|d| {
                            d.insert_persisted(
                                egui::Id::new(pane),
                                egui::PanelState {
                                    outer_rect: egui::Rect::from_min_size(
                                        egui::Pos2::ZERO,
                                        egui::vec2(2000.0, 600.0),
                                    ),
                                },
                            )
                        });
                    }
                }
                let size = egui::vec2(width, 600.0);
                h.frame_sized(size, Vec::new());
                let out = h.frame_sized(size, Vec::new());
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
                let drawn = drawn_text_rects(&out);
                let whole = |text: &str, rect: &egui::Rect, clip: &egui::Rect| {
                    assert!(
                        // Half a pixel of slack: clip rectangles are rounded to the pixel.
                        clip.intersect(screen).expand(0.5).contains_rect(*rect),
                        "{text:?} at {rect:?} cut by {clip:?} at width {width}, panes dragged {dragged}"
                    );
                };
                for control in CONTROLS {
                    let found: Vec<_> = drawn.iter().filter(|(t, _, _)| t == control).collect();
                    assert_eq!(
                        found.len(),
                        1,
                        "{control:?} drawn once at width {width}, panes dragged {dragged}"
                    );
                    whole(control, &found[0].1, &found[0].2);
                }
                // Each of the sixteen square slots carries its number and nothing else.
                let slots: Vec<_> = drawn
                    .iter()
                    .filter(|(t, _, _)| {
                        t.len() == 2 && t.parse::<usize>().is_ok_and(|n| (1..=16).contains(&n))
                    })
                    .collect();
                assert_eq!(
                    slots.len(),
                    presets::SLOTS,
                    "every slot drawn with its number at width {width}"
                );
                slots.iter().for_each(|(t, r, c)| whole(t, r, c));
                // Refresh above all, and the unpin button: icons, so each is placed by its id
                // and its strokes are required to fall inside the window and its clip.
                for (what, salt) in [("Refresh", "refresh"), ("unpin", "unpin /a")] {
                    let at = icon_place(&h, salt);
                    let strokes = strokes_inside(&out, at);
                    assert!(
                        !strokes.is_empty(),
                        "the {what} icon drawn at width {width}, panes dragged {dragged}"
                    );
                    for (r, c) in &strokes {
                        whole(what, r, c);
                    }
                }
                // The access flags close each row on the right, of the tree and of the pinned
                // panel: seen whole, the widget before them is on screen too.
                let flags: Vec<_> = drawn.iter().filter(|(t, _, _)| t == "rw").collect();
                assert_eq!(
                    flags.len(),
                    2,
                    "the tree row and the pinned row at width {width}"
                );
                flags.iter().for_each(|(t, r, c)| whole(t, r, c));
                let pinned: Vec<_> = drawn.iter().filter(|(t, _, _)| t == "/a").collect();
                assert_eq!(pinned.len(), 1, "the pinned row at width {width}");
                whole("/a", &pinned[0].1, &pinned[0].2);
                let band = size.y - ROW_H - 2.0 * GRID;
                let status: Vec<_> = drawn.iter().filter(|(_, r, _)| r.min.y >= band).collect();
                assert!(
                    status.len() >= 4,
                    "the status bar drawn at width {width}: {status:?}"
                );
                status.iter().for_each(|(t, r, c)| whole(t, r, c));
            }
        }
    }

    /// A tab draws a toolbar of its own, under the one with the tabs in it, and PRD 9.1 holds
    /// for it too: whatever the window width, down to its 640 px minimum, and however the side
    /// panes were dragged, no control of it leaves the screen. The JSON tab's copy and save, and
    /// the Traffic tab's filter, its direction bar, Pause, Clear, Export and its count.
    ///
    /// Seen on screen on 2026-11-17 at 640 by 800: the Traffic tab's row did not wrap and its
    /// filter asked for a fixed 192 points of the 224 the centre pane keeps there, so the
    /// direction bar was cut mid word and Pause, Clear and Export were off screen entirely. The
    /// toolbar test of the tab bar did not reach it.
    #[test]
    fn every_control_a_tab_draws_for_itself_stays_on_screen() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        for width in [640.0, 680.0, 720.0, 800.0, 960.0, 1100.0, 1440.0, 1920.0] {
            for dragged in [false, true] {
                let mut h = harness();
                let id = controllable(&mut h, "127.0.0.1", 2345, "S", doc);
                if dragged {
                    // Both side panes as a previous session left them, wider than any window.
                    for pane in ["servers", "work"] {
                        h.ctx.data_mut(|d| {
                            d.insert_persisted(
                                egui::Id::new(pane),
                                egui::PanelState {
                                    outer_rect: egui::Rect::from_min_size(
                                        egui::Pos2::ZERO,
                                        egui::vec2(2000.0, 600.0),
                                    ),
                                },
                            )
                        });
                    }
                }
                // Something in the log, so the Traffic tab draws its rows and its count.
                h.app.act(
                    &h.ctx.clone(),
                    Action::Send(
                        SendReq {
                            server_id: id,
                            path: OscPath::parse("/a").unwrap(),
                            signature: TypeSignature::parse("f").unwrap(),
                            args: vec![OscType::Float(0.25)],
                            readable: true,
                        },
                        SendMode::Final,
                    ),
                );
                let size = egui::vec2(width, 700.0);
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
                let whole = |what: &str, rect: &egui::Rect, clip: &egui::Rect, tab: Tab| {
                    assert!(
                        // Half a pixel of slack: clip rectangles are rounded to the pixel.
                        clip.intersect(screen).expand(0.5).contains_rect(*rect),
                        "{tab:?}: {what:?} at {rect:?} cut by {clip:?} at width {width}, panes \
                         dragged {dragged}"
                    );
                };
                for (tab, texts, icons) in [
                    (
                        Tab::Json,
                        vec!["Whole document, as received"],
                        vec!["json_copy"],
                    ),
                    (
                        Tab::Traffic,
                        vec![
                            "filter path or type tags",
                            "ALL",
                            "IN",
                            "OUT",
                            "PAUSE",
                            "CLEAR",
                        ],
                        vec![],
                    ),
                ] {
                    h.app.view.tab = tab;
                    h.frame_sized(size, Vec::new());
                    let out = h.frame_sized(size, Vec::new());
                    let drawn = drawn_text_rects(&out);
                    for text in texts {
                        let found: Vec<_> = drawn.iter().filter(|(t, _, _)| t == text).collect();
                        assert_eq!(
                            found.len(),
                            1,
                            "{tab:?}: {text:?} drawn once at width {width}, panes dragged \
                             {dragged}"
                        );
                        whole(text, &found[0].1, &found[0].2, tab);
                    }
                    for salt in icons {
                        let at = icon_place(&h, salt);
                        let strokes = strokes_inside(&out, at);
                        assert!(
                            !strokes.is_empty(),
                            "{tab:?}: the {salt} icon drawn at width {width}, panes dragged \
                             {dragged}"
                        );
                        for (r, c) in &strokes {
                            whole(salt, r, c, tab);
                        }
                    }
                    // Wrapping keeps a control on screen; it must not be the everyday answer.
                    // On a window with room to spare the JSON toolbar holds on one line, which
                    // it does only because the text keeps its button's room back from the line
                    // before taking what is left.
                    if tab == Tab::Json && width >= 1100.0 && !dragged {
                        let said = drawn
                            .iter()
                            .find(|(t, _, _)| t == "Whole document, as received")
                            .map(|(_, r, _)| r.center().y)
                            .expect("the line that says what is shown");
                        let at = icon_place(&h, "json_copy").center().y;
                        assert!(
                            (at - said).abs() < ROW_H / 2.0,
                            "json_copy on another line than the text at width {width}: {at} \
                             against {said}"
                        );
                    }
                }
            }
        }
    }

    /// The about box draws its six pieces of information, each found by its text among what the
    /// frame painted, whole, inside the window, inside its clip and not transparent: the name, the
    /// version, Julien Bayle, Structure Void, the license and the repository. It is opened as both
    /// its entries open it, the About button and the macOS application menu: `request_about`.
    /// A box that opens empty, or without any one of them, fails.
    #[test]
    fn the_about_box_draws_its_six_pieces_of_information() {
        let mut h = harness();
        let size = egui::vec2(1100.0, 700.0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        request_about(&h.ctx);
        // The request is taken on the next frame; a modal is sized on its first frame and
        // drawn on the one after.
        let mut out = h.frame(Vec::new());
        for _ in 0..3 {
            out = h.frame(Vec::new());
        }
        assert!(h.app.view.about_open, "the request opened the box");
        let mut drawn: Vec<(String, egui::Rect, egui::Rect, f32)> = Vec::new();
        fn walk(
            shape: &egui::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, egui::Rect, egui::Rect, f32)>,
        ) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, clip, out)),
                egui::Shape::Text(t) => out.push((
                    t.galley.text().to_owned(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                    clip,
                    t.opacity_factor,
                )),
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut drawn);
        }
        let license = env!("CARGO_PKG_LICENSE");
        assert_eq!(
            license, "GPL-3.0-or-later",
            "the manifest declares the license"
        );
        let version = format!("version {}", env!("CARGO_PKG_VERSION"));
        let license_line = format!("License {license}");
        let six: [(&str, &str); 6] = [
            ("the name", "OSCQuery Inspector"),
            ("the version", &version),
            ("the author", "Julien Bayle"),
            ("the studio", "Structure Void"),
            ("the license", &license_line),
            ("the repository", "github.com/gluon/oscq-inspector"),
        ];
        for (what, text) in six {
            let found: Vec<_> = drawn.iter().filter(|(t, ..)| t.contains(text)).collect();
            assert!(
                !found.is_empty(),
                "{what}, {text:?}, is not drawn: {:?}",
                drawn.iter().map(|d| &d.0).collect::<Vec<_>>()
            );
            for (t, rect, clip, opacity) in found {
                assert!(
                    clip.intersect(screen).expand(0.5).contains_rect(*rect),
                    "{what}, {t:?}, at {rect:?}, cut by {clip:?}"
                );
                assert!(*opacity > 0.0, "{what}, {t:?}, drawn transparent");
            }
        }
    }

    /// With no server found, the server pane says since when it has been searching, as a time
    /// of day, so the text holds still: a running count would repaint the window at rest.
    ///
    /// Since 2026-11-18 that line waits on something having really answered: without it the pane
    /// says it is searching and claims nothing, which the test above holds.
    #[test]
    fn with_no_server_found_the_pane_says_since_when_it_searches() {
        let mut h = harness();
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Heard))
            .unwrap();
        h.frame(Vec::new());
        let texts = drawn_texts(&h.frame(Vec::new()));
        let line = texts
            .iter()
            .find(|t| t.starts_with("Searching since "))
            .unwrap_or_else(|| panic!("no search line: {texts:?}"));
        assert!(line.contains("none found"), "{line}");
        let time = line["Searching since ".len()..].split(',').next().unwrap();
        let hm = time.trim_end_matches(" UTC");
        assert!(
            hm.len() == 5 && hm.as_bytes()[2] == b':' && hm.replace(':', "").parse::<u32>().is_ok(),
            "a time of day, {time:?}"
        );
        // Start up, then rest: from then on, one frame and nothing asked for.
        let (_, t, _) = h.frames_until_idle(20.0, &[]);
        let (frames, _, causes) = h.frames_until_idle(t + 60.0, &[]);
        assert_eq!(
            (frames, causes.len()),
            (1, 0),
            "the line asks for no repaint: {causes:?}"
        );
        assert!(
            causes.is_empty(),
            "the line asks for no repaint: {causes:?}"
        );

        // And the state a window with nothing on its network sits in for as long as it is open,
        // where a query of its own goes out every few seconds: that asking is a worker thread
        // sending a packet, it reports nothing while nothing changes, and the window rests
        // (PRD 10).
        h.events
            .send(Event::LocalNetwork(oscq_core::LocalNetwork::Unanswered))
            .unwrap();
        let (_, t, _) = h.frames_until_idle(t + 80.0, &[]);
        let (frames, _, causes) = h.frames_until_idle(t + 60.0, &[]);
        assert_eq!(
            (frames, causes.len()),
            (1, 0),
            "the unanswered lines ask for no repaint: {causes:?}"
        );
    }

    /// On a narrow tree the name gives way first, then the metadata down to the flags, then the
    /// name again; the widget keeps its width throughout, and the columns never take more than
    /// the width given while there is room for the widget and the flags.
    #[test]
    fn narrow_tree_columns_give_up_the_name_then_the_metadata_never_the_widget() {
        let mut previous: Option<Columns> = None;
        for w in (184..=700).rev().step_by(4).map(|w| w as f32) {
            let c = Columns::tree(w);
            assert!(
                c.name + c.control + c.meta <= w + 0.5,
                "{w}: columns wider than the pane"
            );
            assert!(c.control >= style::CONTROL_W, "{w}: the widget narrowed");
            if c.meta < style::META_W {
                assert_eq!(c.meta, style::FLAGS_W, "{w}");
                assert!(
                    w < style::NAME_FLOOR + style::CONTROL_W + style::META_W,
                    "{w}: the metadata gave way while the name could"
                );
            }
            if let Some(p) = previous
                && p.meta == c.meta
            {
                assert!(
                    c.name <= p.name && c.control <= p.control,
                    "{w}: grew while narrowing"
                );
            }
            previous = Some(c);
        }
        assert_eq!(Columns::tree(200.0).meta, style::FLAGS_W);
        assert_eq!(Columns::tree(440.0).meta, style::META_W);
    }

    /// Where the panes' backgrounds were painted, left to right, along the line at `y`: the
    /// spans of every rectangle filled with the panel colour that crosses it, merged.
    fn painted_spans(out: &egui::FullOutput, fill: Color32, y: f32) -> Vec<(f32, f32)> {
        fn walk(shape: &egui::Shape, fill: Color32, y: f32, spans: &mut Vec<(f32, f32)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, fill, y, spans)),
                egui::Shape::Rect(r) if r.fill == fill && r.rect.y_range().contains(y) => {
                    spans.push((r.rect.min.x, r.rect.max.x))
                }
                _ => {}
            }
        }
        let mut spans = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, fill, y, &mut spans);
        }
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut merged: Vec<(f32, f32)> = Vec::new();
        for (lo, hi) in spans {
            match merged.last_mut() {
                // A separator line, one pixel wide, is drawn between two panes, not filled.
                Some(last) if lo <= last.1 + 1.5 => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        merged
    }

    /// The handles of the side panes stop dead at their limits, and each pane follows its handle
    /// whole: dragged past what the centre can give, past the pane's least width, and out of the
    /// window on either side, with nothing pinned to fill the right pane. On every frame of the
    /// drag the window is painted from edge to edge, the handle never passes its limit, and on
    /// release the pane keeps the width it was dragged to.
    #[test]
    fn the_pane_handles_stop_dead_at_their_limits() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        for width in [640.0, 900.0, 1100.0, 1600.0] {
            let mut h = harness();
            controllable(&mut h, "127.0.0.1", 2345, "S", doc);
            let size = egui::vec2(width, 600.0);
            h.frame_sized(size, Vec::new());
            h.frame_sized(size, Vec::new());
            let ctx = h.ctx.clone();
            let fill = ctx.global_style().visuals.panel_fill;
            let y = 300.0;
            let pointer = |x: f32| egui::pos2(x, y);
            for pane in ["work", "servers"] {
                // The handle's place, after checking the window is painted whole.
                let edge = |out: &egui::FullOutput, when: &str| {
                    let spans = painted_spans(out, fill, y);
                    assert!(
                        spans.len() == 1 && spans[0].0 <= 0.5 && spans[0].1 >= width - 0.5,
                        "unpainted gaps {when}, {pane} handle, window {width}: painted {spans:?}"
                    );
                    ctx.read_response(egui::Id::new(pane).with("__resize"))
                        .unwrap()
                        .rect
                        .center()
                        .x
                };
                for targets in [
                    vec![300.0, 100.0, 0.0, -200.0],
                    vec![width - 100.0, width - 20.0, width + 200.0],
                ] {
                    let out = h.frame_sized(size, Vec::new());
                    let start = edge(&out, "before the drag");
                    h.frame_sized(size, vec![egui::Event::PointerMoved(pointer(start))]);
                    h.frame_sized(
                        size,
                        vec![egui::Event::PointerButton {
                            pos: pointer(start),
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: Modifiers::NONE,
                        }],
                    );
                    let servers = egui::PanelState::load(&h.ctx, egui::Id::new("servers"))
                        .unwrap()
                        .outer_rect
                        .max
                        .x;
                    // The leftmost the handle may go, and the rightmost.
                    let (lo, hi) = if pane == "work" {
                        (
                            (servers + style::CENTRE_MIN).min(width - style::WORK_MIN),
                            width - style::WORK_MIN,
                        )
                    } else {
                        (
                            style::SERVERS_MIN,
                            (width - style::CENTRE_MIN - style::WORK_DEFAULT)
                                .max(style::SERVERS_MIN),
                        )
                    };
                    let mut last = start;
                    for x in &targets {
                        let out = h.frame_sized(size, vec![egui::Event::PointerMoved(pointer(*x))]);
                        last = edge(&out, &format!("dragging to {x}"));
                        assert!(
                            (lo - 0.5..=hi + 0.5).contains(&last),
                            "{pane} handle at {last}, dragging to {x}, its range {lo}..{hi}, window {width}"
                        );
                    }
                    if targets[targets.len() - 1] < 0.0 {
                        assert!(
                            (last - lo).abs() < 1.0,
                            "{pane} dragged left stops at {last}, its limit {lo}, window {width}"
                        );
                    } else {
                        assert!(
                            (last - hi).abs() < 1.0,
                            "{pane} dragged right stops at {last}, its limit {hi}, window {width}"
                        );
                    }
                    let end = *targets.last().unwrap();
                    h.frame_sized(
                        size,
                        vec![egui::Event::PointerButton {
                            pos: pointer(end),
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: Modifiers::NONE,
                        }],
                    );
                    h.frame_sized(size, vec![egui::Event::PointerGone]);
                    let out = h.frame_sized(size, Vec::new());
                    let released = edge(&out, "after release");
                    assert!(
                        (released - last).abs() < 0.5,
                        "{pane} handle went from {last} to {released} on release, window {width}"
                    );
                }
            }
        }
    }

    /// A node's access is what its server declares, whatever the connection: when a reconnection
    /// fails, a read write node stays read write, explicit or inferred from `HOST_INFO`, and the
    /// row says nothing can be sent, with the reason, never "read only". The failure is said once.
    /// Real service, synthetic server stopped between the two connections.
    #[test]
    fn a_failed_connection_keeps_the_declared_access_and_says_nothing_can_be_sent() {
        use crate::synthetic::{Reply, SyntheticServer};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "declared":{"FULL_PATH":"/declared","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "inferred":{"FULL_PATH":"/inferred","TYPE":"f","VALUE":[0.25]}}}"#;
        let routes = vec![
            ("/", Reply::json(doc)),
            (
                "/?HOST_INFO",
                Reply::json(
                    r#"{"NAME":"Declares access","OSC_PORT":9,"EXTENSIONS":{"VALUE":true}}"#,
                ),
            ),
        ];
        let server = rt
            .block_on(SyntheticServer::start("127.0.0.1:0", routes))
            .unwrap();
        let key = format!("127.0.0.1:{}", server.addr.port());
        let (ev_tx, ev_rx) = flume::unbounded();
        let commands = oscq_core::service::spawn(rt.handle(), ev_tx, Arc::new(|| {}));
        let ctx = egui::Context::default();
        let app = InspectorApp::with_backend(
            &ctx,
            Backend {
                commands,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            Config {
                manual_entries: vec![key.clone()],
                last_selected: Some(key),
                ..Config::default()
            },
            None,
        );
        let mut h = Harness {
            ctx,
            app,
            commands: flume::unbounded().1,
            events: flume::unbounded().0,
            _rt: rt,
            size: egui::vec2(1100.0, 700.0),
        };
        wait_for(&mut h, "connected", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| e.conn == ConnState::Connected && e.tree.is_some())
        });
        let rows = |a: &InspectorApp| {
            let e = a.state.selected_entry().unwrap();
            let t = e.tree.as_ref().unwrap();
            ["/declared", "/inferred"].map(|p| {
                let node = t.node(p).unwrap();
                let access = node.effective_access(e.value_supported());
                let shown = widget::present(node, access, e.send_blocked().as_deref());
                (access, shown.widget, shown.blocked)
            })
        };
        for (access, widget, blocked) in rows(&h.app) {
            assert_eq!(access, Access::READ_WRITE);
            assert!(widget && blocked.is_none(), "{blocked:?}");
        }

        drop(server);
        let id = h.app.state.selected.unwrap();
        h.app.act(&h.ctx.clone(), Action::Connect(id));
        wait_for(&mut h, "the reconnection to fail", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| matches!(e.conn, ConnState::Failed(_)))
        });
        for (access, widget, blocked) in rows(&h.app) {
            assert_eq!(
                access,
                Access::READ_WRITE,
                "the server's declaration stands"
            );
            assert!(!widget);
            let reason = blocked.unwrap();
            assert!(
                reason.starts_with("not connected: could not connect to "),
                "{reason}"
            );
        }
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(!texts.iter().any(|t| t == "read only"), "{texts:?}");
        assert_eq!(
            texts.iter().filter(|t| *t == CANNOT_SEND).count(),
            2,
            "{texts:?}"
        );
        assert_eq!(texts.iter().filter(|t| *t == "rw").count(), 2, "{texts:?}");
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.contains("could not connect"))
                .count(),
            1,
            "said once: {texts:?}"
        );
    }

    /// The window on the real network service, with `config`, on its own runtime.
    fn service_harness(config: Config) -> Harness {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (ev_tx, ev_rx) = flume::unbounded();
        let commands = oscq_core::service::spawn(rt.handle(), ev_tx, Arc::new(|| {}));
        let ctx = egui::Context::default();
        let app = InspectorApp::with_backend(
            &ctx,
            Backend {
                commands,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            config,
            None,
        );
        Harness {
            ctx,
            app,
            commands: flume::unbounded().1,
            events: flume::unbounded().0,
            _rt: rt,
            size: egui::vec2(1100.0, 700.0),
        }
    }

    /// Max 9 serves OSCQuery on one port and receives OSC on another, and ignores `HOST_INFO`: the
    /// inferred port is wrong. The user sets the port in the status bar; the status bar tells the
    /// three origins apart, sends reach the user's port, the port is kept in the config, and after
    /// a restart the connection takes it again instead of inferring.
    #[test]
    fn a_user_osc_port_replaces_the_inferred_one_and_is_kept() {
        use crate::synthetic::{OscReceiver, Reply, SyntheticServer};
        assert_eq!(
            [
                PortSource::Advertised,
                PortSource::InferredFromHttp,
                PortSource::User
            ]
            .map(port_source_text),
            [
                "port advertised",
                "port inferred from the HTTP port",
                "port set by the user"
            ]
        );
        let root = include_str!("../../../tests/fixtures/max-root.json");
        let host = include_str!("../../../tests/fixtures/max-hostinfo.json");
        // The server and the OSC receiver outlive both windows below.
        let srv = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let osc = srv.block_on(OscReceiver::bind("127.0.0.1:0")).unwrap();
        let server = srv
            .block_on(SyntheticServer::start(
                "127.0.0.1:0",
                vec![("/", Reply::json(root)), ("/?HOST_INFO", Reply::json(host))],
            ))
            .unwrap();
        let key = format!("127.0.0.1:{}", server.addr.port());
        let mut h = service_harness(Config {
            manual_entries: vec![key.clone()],
            last_selected: Some(key.clone()),
            ..Config::default()
        });
        let port_of =
            |a: &InspectorApp| match a.state.selected_entry().and_then(|e| e.destination.clone()) {
                Some(Ok(d)) => Some((d.port, d.port_source)),
                _ => None,
            };
        wait_for(&mut h, "connected", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| e.conn == ConnState::Connected)
        });
        assert_eq!(
            port_of(&h.app),
            Some((server.addr.port(), PortSource::InferredFromHttp))
        );
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            texts
                .iter()
                .any(|t| t.ends_with("port inferred from the HTTP port")),
            "{texts:?}"
        );

        let id = h.app.state.selected.unwrap();
        h.app
            .act(&h.ctx.clone(), Action::SetOscPort(id, Some(osc.port())));
        assert_eq!(h.app.config.osc_ports.get(&key), Some(&osc.port()));
        wait_for(&mut h, "the user's port", |a| {
            port_of(a) == Some((osc.port(), PortSource::User))
        });
        let texts = drawn_texts(&h.frame(Vec::new()));
        assert!(
            texts.iter().any(|t| t.ends_with("port set by the user")),
            "{texts:?}"
        );
        let send = |h: &mut Harness| {
            let req = SendReq {
                server_id: h.app.state.selected.unwrap(),
                path: OscPath::parse("/test/param/fader/normalized").unwrap(),
                signature: TypeSignature::parse("f").unwrap(),
                args: vec![OscType::Double(0.5)],
                readable: false,
            };
            h.app
                .act(&h.ctx.clone(), Action::Send(req, SendMode::Final));
            srv.block_on(osc.recv())
        };
        assert!(matches!(
            send(&mut h),
            rosc::OscPacket::Message(m) if m.addr == "/test/param/fader/normalized"
        ));

        // The config as saved, read back: a restart connects with the user's port.
        let dir = std::env::temp_dir().join(format!("oscq-inspector-port-{}", std::process::id()));
        let path = config::config_path(&dir);
        config::write_atomic(&path, &h.app.config.to_bytes()).unwrap();
        let (saved, warning) = Config::load(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(warning, None);
        assert_eq!(saved.osc_ports.get(&key), Some(&osc.port()));
        let mut restarted = service_harness(saved);
        wait_for(&mut restarted, "reconnected with the user's port", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| e.conn == ConnState::Connected)
        });
        assert_eq!(
            port_of(&restarted.app),
            Some((osc.port(), PortSource::User)),
            "never replaced by the inference"
        );
        assert!(matches!(send(&mut restarted), rosc::OscPacket::Message(_)));
    }

    /// M4: a value changed inside the server reaches the window with no user action. Real
    /// service and WebSocket, synthetic server: the visible method is listened to, the server
    /// pushes a new value, and the row shows it as read.
    #[test]
    fn a_value_changed_on_the_server_appears_without_user_action() {
        let (mut h, server, _osc) = live_harness(
            |key| Config {
                manual_entries: vec![key.to_owned()],
                last_selected: Some(key.to_owned()),
                ..Config::default()
            },
            Vec::new(),
        );
        h.app.act(&h.ctx.clone(), Action::Toggle("/g0".into()));
        wait_for(&mut h, "/g0 visible and listened to", |a| {
            a.view.visible_methods.contains(&"/g0/p0".to_owned())
                && a.state
                    .selected_entry()
                    .is_some_and(|e| e.listening.contains("/g0/p0"))
        });
        h._rt.block_on(
            server
                .ws
                .wait("LISTEN /g0/p0", |w| w.listens().contains("/g0/p0")),
        );
        for _ in 0..20 {
            h.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(10));
        }
        let e = h.app.state.selected_entry().unwrap();
        assert_eq!(e.ws, WsState::Open, "listening, nothing received: not live");
        assert!(!values_text(e).unwrap().0.contains("live"));
        // Two methods, two values: each row shows its own, nothing copied from one to another.
        server.ws.push(crate::synthetic::Push::Osc(
            "/g0/p0".into(),
            vec![OscType::Float(0.25)],
        ));
        server.ws.push(crate::synthetic::Push::Osc(
            "/g0/p1".into(),
            vec![OscType::Float(0.75)],
        ));
        let shown = |a: &InspectorApp, path: &str| {
            a.state
                .selected_entry()
                .and_then(|e| e.tree.as_ref())
                .and_then(|t| t.node(path).map(|n| shown_value(t, n, true)))
        };
        wait_for(&mut h, "the pushed values", |a| {
            shown(a, "/g0/p0") == Some(Shown::Read("0.250".into()))
                && shown(a, "/g0/p1") == Some(Shown::Read("0.750".into()))
        });
        assert_eq!(
            shown(&h.app, "/g0/p2"),
            Some(Shown::Read("0.500".into())),
            "a method nothing was pushed to keeps its document value"
        );
        // The server's `?VALUE` answers what it pushed, without an error.
        h.app
            .act(&h.ctx.clone(), Action::RefreshValue("/g0/p1".into()));
        for _ in 0..30 {
            h.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shown(&h.app, "/g0/p1"), Some(Shown::Read("0.750".into())));
        assert_eq!(h.app.state.selected_entry().unwrap().last_error, None);
        let e = h.app.state.selected_entry().unwrap();
        assert_eq!(e.ws, WsState::Live, "live once the server has sent a value");
        assert_eq!(values_text(e).unwrap().0, "values live over the WebSocket");
        assert!(
            e.traffic
                .view("", traffic::DirFilter::All)
                .iter()
                .any(|r| r.direction == oscq_core::Direction::In && r.path == "/g0/p0"),
            "logged as received"
        );
    }

    /// PRD 7.4: values are fetched after a send only when nothing pushes them. A listened method on
    /// a WebSocket that notifies gets no refresh after a committed send; on a silent socket, or no
    /// socket, it does.
    #[test]
    fn no_refresh_after_a_send_when_the_value_is_pushed() {
        let mut h = harness();
        let id = connected(&mut h, &flat_tree(3));
        h.frame(Vec::new());
        h.frame(Vec::new());
        h.sent();
        let req = || SendReq {
            server_id: id,
            path: OscPath::parse("/p001").unwrap(),
            signature: TypeSignature::parse("f").unwrap(),
            args: vec![OscType::Double(0.3)],
            readable: true,
        };
        let refresh_of = |cmds: Vec<Command>| -> Vec<bool> {
            cmds.into_iter()
                .filter_map(|c| match c {
                    Command::SendOsc { refresh_after, .. } => Some(refresh_after),
                    _ => None,
                })
                .collect()
        };
        let ctx = h.ctx.clone();
        let mut seen = Vec::new();
        for state in [
            None,
            Some(oscq_core::TransportState::WebSocketOpen),
            Some(oscq_core::TransportState::WebSocketLive),
        ] {
            if let Some(state) = state {
                h.events
                    .send(Event::TransportState {
                        server_id: id,
                        state,
                    })
                    .unwrap();
                h.frame(Vec::new());
            }
            assert!(h.app.state.entry(id).unwrap().listening.contains("/p001"));
            h.app.act(&ctx, Action::Send(req(), SendMode::Final));
            seen.extend(refresh_of(h.sent()));
        }
        assert_eq!(
            seen,
            [true, true, false],
            "no socket, silent socket, notifying socket"
        );
    }

    // ------------------------------------------------------------ peers, map, listener badge

    /// A server entered by hand at `ip:port`, shown as `name`, which its `HOST_INFO` gives
    /// too, declaring the peers extension or not, connected, with `doc` loaded.
    fn peer_server(
        h: &mut Harness,
        name: &str,
        ip: &str,
        port: u16,
        declares: bool,
        doc: &str,
    ) -> ServerId {
        let s = DiscoveredServer {
            id: ServerId::next(),
            kind: ServiceKind::OscQuery,
            name: name.into(),
            host: ip.into(),
            port,
            addresses: Vec::new(),
            origin: Origin::Manual,
            stale: false,
        };
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        let extensions = if declares {
            r#""VALUE":true,"PEERS":true,"CLIENT_NAME":true"#
        } else {
            r#""VALUE":true"#
        };
        let host_info = format!(r#"{{"NAME":"{name}","EXTENSIONS":{{{extensions}}}}}"#);
        let (info, diagnostics) = oscq_core::HostInfo::parse(host_info.as_bytes()).unwrap();
        let destination = info.osc_destination(ip, port);
        for event in [
            Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            },
            Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(doc),
                report: parse_document(doc.as_bytes()).unwrap(),
            },
            Event::TransportState {
                server_id: id,
                state: oscq_core::TransportState::HttpOnly,
            },
        ] {
            h.events.send(event).unwrap();
        }
        h.frame(Vec::new());
        id
    }

    /// The answer to a reading of `?PEERS` that arrived `age` ago.
    fn peers_read(
        id: ServerId,
        age: Duration,
        reply: serde_json::Value,
        this_client: Option<usize>,
    ) -> Event {
        let (peers, _) = oscq_core::Peers::parse(reply.to_string().as_bytes()).unwrap();
        Event::Peers {
            server_id: id,
            at: Instant::now() - age,
            result: Ok(oscq_core::PeersReading { peers, this_client }),
        }
    }

    /// The servers asked for their peers by `cmds`, with whether each was asked quietly.
    fn peers_asked(cmds: &[Command]) -> Vec<(ServerId, bool)> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::RefreshPeers { server_id, quiet } => Some((*server_id, *quiet)),
                _ => None,
            })
            .collect()
    }

    const EDGE_COLOURS: [Color32; 4] = [
        map::EDGE_CLIENT,
        map::EDGE_SENDER,
        map::EDGE_AMBIGUOUS,
        map::EDGE_STALE,
    ];

    /// The edges the frame drew: every line segment and every circle stroked in one of the
    /// colours kept for edges, in the order they were painted. A straight edge is its line,
    /// whole or in dashes, then the two strokes of its head; a loop is one circle.
    #[derive(Default)]
    struct DrawnEdges {
        segments: Vec<([egui::Pos2; 2], Color32)>,
        loops: Vec<(egui::Pos2, f32, Color32)>,
    }

    impl DrawnEdges {
        fn of(&self, colour: Color32) -> Vec<[egui::Pos2; 2]> {
            self.segments
                .iter()
                .filter(|(_, c)| *c == colour)
                .map(|(p, _)| *p)
                .collect()
        }

        /// Where the one edge drawn in `colour` starts, at the peer, and where its head is, at
        /// the server.
        fn ends(&self, colour: Color32) -> (egui::Pos2, egui::Pos2) {
            let of = self.of(colour);
            assert!(
                of.len() >= 3,
                "a line and the two strokes of its head: {of:?}"
            );
            (of[0][0], of[of.len() - 1][0])
        }
    }

    fn drawn_edges(out: &egui::FullOutput) -> DrawnEdges {
        fn walk(shape: &egui::Shape, edges: &mut DrawnEdges) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, edges)),
                egui::Shape::LineSegment { points, stroke }
                    if EDGE_COLOURS.contains(&stroke.color) =>
                {
                    edges.segments.push((*points, stroke.color))
                }
                egui::Shape::Circle(c) if EDGE_COLOURS.contains(&c.stroke.color) => {
                    edges.loops.push((c.center, c.radius, c.stroke.color))
                }
                _ => {}
            }
        }
        let mut edges = DrawnEdges::default();
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut edges);
        }
        edges
    }

    /// What the centre pane shows, as the glyphs laid out and where: between the two side
    /// panes, under the toolbar's first line and above the status bar. On the map tab, the
    /// titles and lines of the nodes and the labels of the edges.
    fn centre_texts(h: &Harness, out: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        let pane = |name: &str| {
            egui::PanelState::load(&h.ctx, egui::Id::new(name))
                .unwrap()
                .outer_rect
        };
        let (left, right, bottom) = (
            pane("servers").max.x,
            pane("work").min.x,
            pane("status").min.y,
        );
        shown_texts(out)
            .into_iter()
            .filter(|(_, r, _)| {
                r.min.x >= left
                    && r.max.x <= right
                    && r.min.y > ROW_H + 2.0 * GRID
                    && r.max.y < bottom
            })
            .map(|(t, r, _)| (t, r))
            .collect()
    }

    /// Where the centre pane shows `text`, once.
    fn centre_place(h: &Harness, out: &egui::FullOutput, text: &str) -> egui::Rect {
        let found: Vec<egui::Rect> = centre_texts(h, out)
            .into_iter()
            .filter(|(t, _)| t == text)
            .map(|(_, r)| r)
            .collect();
        assert_eq!(found.len(), 1, "{text:?} shown once in the centre");
        found[0]
    }

    /// The listener badges the frame drew in the tree, as (the name on the badge's row, the
    /// count on the badge): each rectangle filled with the badge's colour, the text inside it,
    /// and the name shown at its height in the centre pane.
    fn drawn_badges(h: &Harness, out: &egui::FullOutput) -> Vec<(String, String)> {
        fn walk(shape: &egui::Shape, rects: &mut Vec<egui::Rect>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, rects)),
                egui::Shape::Rect(r) if r.fill == map::EDGE_CLIENT => rects.push(r.rect),
                _ => {}
            }
        }
        let mut pills = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut pills);
        }
        let texts = centre_texts(h, out);
        let mut badges: Vec<(f32, String, String)> = pills
            .into_iter()
            .map(|pill| {
                let inside: Vec<&String> = texts
                    .iter()
                    .filter(|(_, r)| pill.contains(r.center()))
                    .map(|(t, _)| t)
                    .collect();
                assert_eq!(inside.len(), 1, "one count in the badge at {pill:?}");
                // The row's name: the leftmost text at the badge's height, the expander of a
                // container left aside.
                let name = texts
                    .iter()
                    .filter(|(t, r)| {
                        (r.center().y - pill.center().y).abs() < ROW_H / 2.0 && t != "+" && t != "-"
                    })
                    .min_by(|a, b| a.1.min.x.total_cmp(&b.1.min.x))
                    .map(|(t, _)| t.clone())
                    .unwrap();
                (pill.center().y, name, inside[0].clone())
            })
            .collect();
        badges.sort_by(|a, b| a.0.total_cmp(&b.0));
        badges.into_iter().map(|(_, n, c)| (n, c)).collect()
    }

    const ONE_METHOD: &str = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;

    fn max_listening_to_a() -> serde_json::Value {
        serde_json::json!({"CLIENTS": [
            {"IP": "10.0.0.9", "PORT": 40001, "NAME": "Max", "LISTEN": ["/a"], "PACKETS": 4}
        ]})
    }

    /// M7: without the declaration, no edge and no badge. A server whose `HOST_INFO` does not
    /// declare `PEERS` is drawn on the map, labelled as not publishing its peers, with no edge;
    /// its tree carries no badge, and its column says the listeners are not published, which
    /// is not what it says of a server whose peers listen to nothing. It is never asked for
    /// its peers, and an answer that arrives all the same shows nothing. The same answer from
    /// a server that declares draws its edge and its badge.
    #[test]
    fn a_server_that_declares_nothing_has_no_edge_and_no_badge() {
        let mut h = harness();
        h.size = MAP_WINDOW;
        let declares = peer_server(&mut h, "Declares", "10.0.0.1", 5000, true, ONE_METHOD);
        let silent = peer_server(&mut h, "Silent", "10.0.0.2", 5000, false, ONE_METHOD);
        for id in [declares, silent] {
            h.events
                .send(peers_read(id, Duration::ZERO, max_listening_to_a(), None))
                .unwrap();
        }
        // The tree of the server that declares nothing, which is the selected one.
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        assert_eq!(drawn_badges(&h, &out), [], "no badge");
        centre_place(&h, &out, "listeners: not published by this server");
        // The same tree, the same answer, on the server that declares.
        h.app.act(&h.ctx.clone(), Action::SelectServer(declares));
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        assert_eq!(drawn_badges(&h, &out), [("a".to_owned(), "1".to_owned())]);
        let header: Vec<String> = centre_texts(&h, &out)
            .into_iter()
            .map(|(t, _)| t)
            .filter(|t| t.starts_with("listeners"))
            .collect();
        assert_eq!(header.len(), 1, "{header:?}");
        assert!(header[0].starts_with("listeners as of "), "{header:?}");

        // The map: both servers drawn, one edge, to the server that declares.
        h.app.view.tab = Tab::Map;
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        let silent_node = centre_place(&h, &out, "Silent");
        let declares_node = centre_place(&h, &out, "Declares");
        let label = centre_place(&h, &out, "does not publish its peers");
        assert!(
            (label.center().x - silent_node.center().x).abs() < 120.0
                && label.min.y > silent_node.max.y
                && label.min.y - silent_node.max.y < 60.0,
            "the label is the silent server's: {label:?} under {silent_node:?}"
        );
        let edges = drawn_edges(&out);
        assert!(edges.loops.is_empty());
        assert_eq!(
            edges.segments.len(),
            3,
            "one edge, its line and its head: {:?}",
            edges.segments
        );
        let (from, head) = edges.ends(map::EDGE_CLIENT);
        let max_node = centre_place(&h, &out, "Max");
        let near = |p: egui::Pos2, r: egui::Rect| r.expand(60.0).distance_to_pos(p);
        assert!(
            near(head, declares_node) < near(head, silent_node)
                && near(from, max_node) < near(from, silent_node),
            "from Max at {from:?} to the server that declares at {head:?}, not to the silent one"
        );

        // Never asked: not when its tree was opened, not when the map was, not by the timer.
        for t in [300.0, 302.0, 304.0] {
            h.frame_at(t, Vec::new());
        }
        let asked: Vec<ServerId> = peers_asked(&h.sent())
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(asked.contains(&declares), "the one that declares is asked");
        assert!(!asked.contains(&silent), "the silent one never is");
    }

    /// M7: the badge matches exactly, because `LISTEN` is not recursive. A method carries the
    /// count of the peers that listen to its own full path, `/foo` here, a method with children
    /// as VVOSCQueryProtocol servers publish. Its children do not carry it; a container that is
    /// not a method never does, listed or not, `/g` here; an address that only starts like
    /// another is another. This application, which listens to every method on screen, is left out. When
    /// the column narrows to the access flags, it says the badges are not shown.
    #[test]
    fn the_listener_badge_matches_the_full_path_exactly() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "ab":{"FULL_PATH":"/ab","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "abc":{"FULL_PATH":"/abc","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "foo":{"FULL_PATH":"/foo","TYPE":"f","ACCESS":3,"VALUE":[0.5],"CONTENTS":{
                "bar":{"FULL_PATH":"/foo/bar","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}},
            "g":{"FULL_PATH":"/g","CONTENTS":{
                "x":{"FULL_PATH":"/g/x","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}},
            "quiet":{"FULL_PATH":"/quiet","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        let id = peer_server(&mut h, "S", "10.0.0.1", 5000, true, doc);
        let ctx = h.ctx.clone();
        h.app.act(&ctx, Action::Toggle("/foo".into()));
        h.app.act(&ctx, Action::Toggle("/g".into()));
        h.events
            .send(peers_read(
                id,
                Duration::ZERO,
                serde_json::json!({"CLIENTS": [
                    {"IP": "10.0.0.9", "PORT": 40001, "NAME": "Max",
                     "LISTEN": ["/foo", "/g", "/ab", "/foo"]},
                    {"IP": "10.0.0.8", "PORT": 40004, "LISTEN": ["/foo"]},
                    {"IP": "10.0.0.50", "PORT": 40009, "NAME": APP_NAME,
                     "LISTEN": ["/ab", "/abc", "/foo", "/foo/bar", "/g/x", "/quiet"]}
                ]}),
                Some(2),
            ))
            .unwrap();
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        let rows: Vec<String> = ["ab", "abc", "foo", "bar", "g", "x", "quiet"]
            .iter()
            .map(|n| {
                centre_place(&h, &out, n);
                (*n).to_owned()
            })
            .collect();
        assert_eq!(rows.len(), 7, "every row is on screen");
        assert_eq!(
            drawn_badges(&h, &out),
            [
                ("ab".to_owned(), "1".to_owned()),
                ("foo".to_owned(), "2".to_owned())
            ],
            "/ab and /foo, and nothing else"
        );
        // Who they are, as the badge names them on hover.
        let e = h.app.state.entry(id).unwrap();
        let PeersView::Read { snapshot, .. } = e.peers_view() else {
            panic!("a reading")
        };
        let names =
            |path: &str| -> Vec<String> { snapshot.listeners(path).map(client_label).collect() };
        assert_eq!(names("/foo"), ["Max", "unnamed client 10.0.0.8:40004"]);
        assert_eq!(names("/ab"), ["Max"]);
        for unlistened in ["/abc", "/foo/bar", "/g/x", "/quiet", "/fo", "/foo/", "/"] {
            assert_eq!(names(unlistened), Vec::<String>::new(), "{unlistened}");
        }

        // Narrowed to the flags, the column holds no badge, and says so.
        let narrow = egui::vec2(640.0, 700.0);
        h.frame_sized(narrow, Vec::new());
        h.frame_sized(narrow, Vec::new());
        let out = h.frame_sized(narrow, Vec::new());
        assert_eq!(drawn_badges(&h, &out), []);
        centre_place(&h, &out, "listeners: not shown at this width");
    }

    /// PRD 9.10 as amended on 2026-11-14: the badge counts the peers other than this
    /// application. Its own connection, found by the address of its own socket, listens to
    /// every method on screen and badges none. A client that gave the same name from another
    /// socket is another peer, and counts. Behind an address translation this application is
    /// not found, and its connection counts as any peer's.
    #[test]
    fn the_badge_counts_the_peers_other_than_this_application() {
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "mine":{"FULL_PATH":"/mine","TYPE":"f","ACCESS":3,"VALUE":[0.5]},
            "both":{"FULL_PATH":"/both","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        let id = peer_server(&mut h, "S", "10.0.0.1", 5000, true, doc);
        let reply = serde_json::json!({"CLIENTS": [
            {"IP": "10.0.0.50", "PORT": 40009, "NAME": APP_NAME, "LISTEN": ["/mine", "/both"]},
            {"IP": "10.0.0.51", "PORT": 40010, "NAME": APP_NAME, "LISTEN": ["/both"]}
        ]});
        let badges = |h: &mut Harness, this_client| {
            h.events
                .send(peers_read(id, Duration::ZERO, reply.clone(), this_client))
                .unwrap();
            h.frame(Vec::new());
            let out = h.frame(Vec::new());
            centre_place(h, &out, "mine");
            drawn_badges(h, &out)
        };
        assert_eq!(
            badges(&mut h, Some(0)),
            [("both".to_owned(), "1".to_owned())],
            "its own listens left out, the namesake counted"
        );
        assert_eq!(
            badges(&mut h, None),
            [
                ("both".to_owned(), "2".to_owned()),
                ("mine".to_owned(), "1".to_owned())
            ],
            "not found behind a translation: counted as a peer"
        );
    }

    /// A window in which the maps of the tests below are drawn large enough to be read: a map
    /// draws no text under the readable size (PRD 9.10, `map::READABLE`).
    const MAP_WINDOW: egui::Vec2 = egui::vec2(2400.0, 1500.0);

    /// Eight servers that publish their peers, three named peers each, read: the map of the
    /// map budgets.
    fn eight_servers_and_24_peers(h: &mut Harness) {
        let ids: Vec<ServerId> = (0..8)
            .map(|i| {
                peer_server(
                    h,
                    &format!("map {i}"),
                    &format!("10.0.0.{}", i + 1),
                    5000,
                    true,
                    ONE_METHOD,
                )
            })
            .collect();
        for (i, id) in ids.iter().enumerate() {
            let clients: Vec<serde_json::Value> = (0..3)
                .map(|c| {
                    serde_json::json!({
                        "IP": format!("10.1.{i}.{}", c + 1), "PORT": 40000 + c,
                        "NAME": format!("peer {i}.{c}"), "PACKETS": 10 * c
                    })
                })
                .collect();
            h.events
                .send(peers_read(
                    *id,
                    Duration::ZERO,
                    serde_json::json!({ "CLIENTS": clients }),
                    None,
                ))
                .unwrap();
        }
    }

    /// One text the map drew: its glyphs, an ellipsis included; where on screen; its size on
    /// screen, the size it was laid out at times the scale of its layer.
    #[derive(Debug, Clone)]
    struct MapText {
        shown: String,
        rect: egui::Rect,
        size: f32,
        colour: Color32,
    }

    /// What a frame drew of the map: its canvas, the clip of the map's layer; the nodes drawn as
    /// boxes or chips, the rectangles filled with the ground of a node; and every text.
    fn drawn_map(
        h: &Harness,
        out: &egui::FullOutput,
    ) -> (egui::Rect, Vec<egui::Rect>, Vec<MapText>) {
        let ground = h.ctx.global_style().visuals.extreme_bg_color;
        let pane = egui::PanelState::load(&h.ctx, egui::Id::new("work"))
            .unwrap()
            .outer_rect;
        // Since the visual refresh a control's own ground and the node's are one grey, so the
        // canvas is told from the side panes by its place and not by its fill alone: it lies
        // between them. Without this the theme box and About, in the server pane's footer,
        // count as two more nodes.
        let servers = egui::PanelState::load(&h.ctx, egui::Id::new("servers"))
            .unwrap()
            .outer_rect;
        let mut nodes_clips = Vec::new();
        let mut texts = Vec::new();
        fn walk(
            shape: &egui::Shape,
            clip: egui::Rect,
            ground: Color32,
            nodes: &mut Vec<(egui::Rect, egui::Rect)>,
            texts: &mut Vec<(egui::Rect, std::sync::Arc<egui::Galley>, egui::Pos2)>,
        ) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, ground, nodes, texts)),
                egui::Shape::Rect(r) if r.fill == ground => nodes.push((r.rect, clip)),
                egui::Shape::Text(t) => texts.push((clip, t.galley.clone(), t.pos)),
                _ => {}
            }
        }
        for c in &out.shapes {
            walk(&c.shape, c.clip_rect, ground, &mut nodes_clips, &mut texts);
        }
        // The map's layer is clipped to its canvas: right of the server pane, left of the work
        // pane, below the toolbar.
        let mut canvas = None;
        let mut nodes = Vec::new();
        for (r, clip) in nodes_clips {
            if clip.min.x >= servers.max.x - 1.0
                && clip.max.x <= pane.min.x + 1.0
                && clip.min.y > ROW_H
            {
                canvas = Some(clip);
                nodes.push(r);
            }
        }
        let canvas = canvas.expect("nodes drawn on the map");
        let mut drawn = Vec::new();
        for (clip, galley, pos) in texts {
            if clip != canvas {
                continue;
            }
            let font = galley.job.sections[0].format.font_id.clone();
            let logical = h.ctx.fonts_mut(|f| f.row_height(&font));
            let rows = galley.rows.len().max(1) as f32;
            let shown: String = galley
                .rows
                .iter()
                .flat_map(|r| r.glyphs.iter().map(|g| g.chr))
                .collect();
            drawn.push(MapText {
                shown,
                rect: galley.rect.translate(pos.to_vec2()),
                size: font.size * galley.rect.height() / (logical * rows),
                colour: galley.job.sections[0].format.color,
            });
        }
        (canvas, nodes, drawn)
    }

    /// A map shown in a window of `size`, after Fit: what it drew.
    fn fitted_map(
        h: &mut Harness,
        size: egui::Vec2,
    ) -> (egui::Rect, Vec<egui::Rect>, Vec<MapText>) {
        h.app.view.tab = Tab::Map;
        h.frame_sized(size, Vec::new());
        h.app.view.map_moved = false;
        h.app.view.map_fitted = None;
        h.frame_sized(size, Vec::new());
        let out = h.frame_sized(size, Vec::new());
        drawn_map(h, &out)
    }

    /// The edge labels of the eight servers' map, as drawn.
    fn is_edge_label(t: &MapText) -> bool {
        t.shown.ends_with("packets") || t.shown == "no packet"
    }

    /// PRD 9.10 and the decision of 2026-11-14: eight servers and 24 peers in the default window,
    /// after Fit. Every server's name is drawn, whole, at a readable size, inside the canvas,
    /// covered by no other text; no text is drawn under the readable size; and an edge's label
    /// is drawn only if every client's name is.
    #[test]
    fn eight_servers_and_24_peers_in_the_default_window_show_every_server_name_readable() {
        let mut h = harness();
        eight_servers_and_24_peers(&mut h);
        let (canvas, _, texts) = fitted_map(&mut h, egui::vec2(1100.0, 700.0));
        for i in 0..8 {
            let name = format!("map {i}");
            let drawn: Vec<&MapText> = texts.iter().filter(|t| t.shown == name).collect();
            assert_eq!(drawn.len(), 1, "{name} drawn whole, once: {texts:?}");
            let t = drawn[0];
            assert!(
                t.size >= map::READABLE - 0.01,
                "{name} at {:.1} points",
                t.size
            );
            assert!(
                canvas.contains_rect(t.rect),
                "{name} inside the canvas: {:?}",
                t.rect
            );
            let covered: Vec<&str> = texts
                .iter()
                .filter(|o| o.shown != name && o.rect.intersects(t.rect))
                .map(|o| o.shown.as_str())
                .collect();
            assert!(covered.is_empty(), "{name} covered by {covered:?}");
        }
        for t in &texts {
            assert!(
                t.size >= map::READABLE - 0.01,
                "{:?} at {:.1} points",
                t.shown,
                t.size
            );
        }
        let clients = texts
            .iter()
            .filter(|t| t.shown.starts_with("peer "))
            .count();
        if texts.iter().any(is_edge_label) {
            assert_eq!(clients, 24, "an edge label drawn, so every client's name");
        }
    }

    /// When room is short, the edge labels go first, then the clients' names, never a server's.
    /// A canvas too narrow to read the edges' labels draws none, and still every server's name;
    /// three clients set by hand on one spot lose some of their names, the edge labels all of
    /// theirs, the servers none of theirs.
    #[test]
    fn edge_labels_go_first_then_client_names_never_a_server_name() {
        // Too narrow: at the least zoom, 11 point labels are not readable, 13 point names are.
        let mut h = harness();
        eight_servers_and_24_peers(&mut h);
        let (canvas, _, texts) = fitted_map(&mut h, egui::vec2(800.0, 900.0));
        assert!(!texts.iter().any(is_edge_label), "no edge label: {texts:?}");
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.shown.starts_with("peer "))
                .count(),
            24
        );
        for i in 0..8 {
            let t = texts
                .iter()
                .find(|t| t.shown == format!("map {i}"))
                .unwrap();
            assert!(t.size >= map::READABLE - 0.01 && canvas.contains_rect(t.rect));
        }
        // Names with no room, at a scale where the edges' labels would be readable: three
        // clients set by hand on one spot, where their names can only cover each other. What
        // keeps the labels out is a client's name left out, nothing else.
        let mut config = Config::default();
        for c in 0..3 {
            let node = format!("client peer 0.{c}@10.1.0.{}", c + 1);
            config.set_map_position(&node, egui::vec2(0.5, 0.5));
        }
        let mut h = harness_with(config);
        eight_servers_and_24_peers(&mut h);
        let (canvas, _, texts) = fitted_map(&mut h, egui::vec2(1600.0, 1000.0));
        let server = texts.iter().find(|t| t.shown == "map 0").unwrap();
        assert!(
            server.size * style::SMALL / style::BODY >= map::READABLE,
            "an 11 point label would be readable here: names at {:.1} points",
            server.size
        );
        let clients = texts
            .iter()
            .filter(|t| t.shown.starts_with("peer "))
            .count();
        assert!(clients < 24, "some clients' names left out: {clients}");
        assert!(
            !texts.iter().any(is_edge_label),
            "no edge label once a name is left out"
        );
        for i in 0..8 {
            let t = texts
                .iter()
                .find(|t| t.shown == format!("map {i}"))
                .unwrap();
            assert!(t.size >= map::READABLE - 0.01 && canvas.contains_rect(t.rect));
        }
        for t in &texts {
            assert!(
                t.size >= map::READABLE - 0.01,
                "{:?} at {:.1} points",
                t.shown,
                t.size
            );
        }
    }

    /// A server entered by hand at `127.0.0.1:port`, listed under that address as a manual
    /// entry is, whose `HOST_INFO` declares `name`, or nothing, connected, with `peers` read.
    fn declared_server(
        h: &mut Harness,
        port: u16,
        name: Option<&str>,
        peers: serde_json::Value,
    ) -> ServerId {
        let address = format!("127.0.0.1:{port}");
        let s = DiscoveredServer {
            id: ServerId::next(),
            kind: ServiceKind::OscQuery,
            name: address.clone(),
            host: "127.0.0.1".into(),
            port,
            addresses: Vec::new(),
            origin: Origin::Manual,
            stale: false,
        };
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        let host_info = match name {
            Some(n) => format!(r#"{{"NAME":"{n}","EXTENSIONS":{{"VALUE":true,"PEERS":true}}}}"#),
            None => r#"{"EXTENSIONS":{"VALUE":true,"PEERS":true}}"#.to_owned(),
        };
        let (info, diagnostics) = oscq_core::HostInfo::parse(host_info.as_bytes()).unwrap();
        let destination = info.osc_destination("127.0.0.1", port);
        for event in [
            Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            },
            Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(ONE_METHOD),
                report: parse_document(ONE_METHOD.as_bytes()).unwrap(),
            },
            Event::TransportState {
                server_id: id,
                state: oscq_core::TransportState::HttpOnly,
            },
            peers_read(id, Duration::ZERO, peers, None),
        ] {
            h.events.send(event).unwrap();
        }
        h.frame(Vec::new());
        id
    }

    /// The setup of the capture of 2026-11-14: four servers entered by hand at 127.0.0.1:5801
    /// to 5804, declaring Lumieres, Spatialisation, Plancher and Capteurs, and a fifth that
    /// declares no name; Lumieres has Spatialisation and Plancher among its clients and a UDP
    /// source, so that the map has a cluster and nodes outside it.
    const DECLARED: [&str; 4] = ["Lumieres", "Spatialisation", "Plancher", "Capteurs"];

    fn five_servers_and_a_udp_source(h: &mut Harness) -> Vec<ServerId> {
        let mut ids = Vec::new();
        for (k, name) in DECLARED.iter().enumerate() {
            let peers = if k == 0 {
                serde_json::json!({
                    "CLIENTS": [
                        {"IP": "127.0.0.1", "PORT": 40001, "NAME": "Spatialisation", "PACKETS": 3},
                        {"IP": "127.0.0.1", "PORT": 40002, "NAME": "Plancher", "PACKETS": 5}
                    ],
                    "SENDERS": [{"IP": "10.0.0.77", "PORT": 9000, "PACKETS": 12}]
                })
            } else {
                serde_json::json!({ "CLIENTS": [] })
            };
            ids.push(declared_server(h, 5801 + k as u16, Some(name), peers));
        }
        ids.push(declared_server(
            h,
            5805,
            None,
            serde_json::json!({ "CLIENTS": [] }),
        ));
        ids
    }

    /// PRD 9.10 and CLAUDE.md law 2, met on a capture of 2026-11-14: a server entered by hand is
    /// listed under its address, and its `HOST_INFO` declares a name; the map carries the name
    /// it declares, its address on the line below. A server that declares none keeps the name it
    /// was entered under. Five such servers and a UDP source in a window of 1600 by 1000: drawn
    /// in full, every line readable, and the map takes the canvas, its box at least 80 percent
    /// of each side.
    #[test]
    fn five_servers_and_a_udp_source_draw_in_full_with_declared_names_over_the_canvas() {
        let mut h = harness();
        five_servers_and_a_udp_source(&mut h);
        let size = egui::vec2(1600.0, 1000.0);
        h.size = size;
        let (canvas, nodes, texts) = fitted_map(&mut h, size);
        let shown = |text: &str| texts.iter().filter(|t| t.shown == text).count();
        for (k, name) in DECLARED.iter().enumerate() {
            assert_eq!(shown(name), 1, "{name} drawn: {texts:?}");
            assert_eq!(
                shown(&format!("127.0.0.1:{}", 5801 + k)),
                1,
                "and its address"
            );
        }
        assert_eq!(
            shown("127.0.0.1:5805"),
            2,
            "no name declared: its address, twice"
        );
        assert_eq!(shown("UDP source"), 1);
        assert_eq!(shown("connected"), 5, "in full: every server's lines");
        for t in &texts {
            assert!(
                t.size >= map::READABLE - 0.01,
                "{:?} at {:.1}",
                t.shown,
                t.size
            );
        }
        assert_eq!(
            nodes.len(),
            6,
            "five servers and the UDP source, each a box"
        );
        let bbox = nodes.iter().fold(egui::Rect::NOTHING, |a, r| a.union(*r));
        let cover = bbox.size() / canvas.size();
        assert!(
            canvas.expand(1.0).contains_rect(bbox),
            "the whole map in view"
        );
        assert!(
            cover.x >= 0.8 && cover.y >= 0.8,
            "the box covers {:.2} x {:.2} of the canvas",
            cover.x,
            cover.y
        );
    }

    /// An edge's label never covers a node: placed elsewhere along its edge, or not drawn. Met on
    /// a capture of 2026-11-14 at 1600 by 1000, a "no packet" label drawn over the titles of two
    /// nodes. Here Capteurs is set by hand on the middle of the edge from Spatialisation to
    /// Lumieres, where that edge's label would go: no label covers the box of a node, in full
    /// and in compact, and the labels still find a place.
    #[test]
    fn an_edge_label_never_covers_a_node() {
        for size in [egui::vec2(1600.0, 1000.0), egui::vec2(1100.0, 700.0)] {
            let mut config = Config::default();
            config.set_map_position("server 127.0.0.1:5801", egui::vec2(0.2, 0.5));
            config.set_map_position("server 127.0.0.1:5802", egui::vec2(0.8, 0.5));
            config.set_map_position("server 127.0.0.1:5804", egui::vec2(0.5, 0.5));
            let mut h = harness_with(config);
            h.size = size;
            five_servers_and_a_udp_source(&mut h);
            let (_, nodes, texts) = fitted_map(&mut h, size);
            let labels: Vec<&MapText> = texts
                .iter()
                .filter(|t| t.shown.ends_with("packets") || t.shown == "no packet")
                .collect();
            for label in &labels {
                for node in &nodes {
                    assert!(
                        !label.rect.intersects(*node),
                        "{size:?}: {:?} at {:?} covers the node at {node:?}",
                        label.shown,
                        label.rect
                    );
                }
            }
            if size.x > 1500.0 {
                assert!(
                    labels.iter().any(|t| t.shown == "3 packets"),
                    "the covered label placed elsewhere on its edge: {texts:?}"
                );
            }
        }
    }

    /// The setup seen after Release on 2026-11-14: this application connected to three servers,
    /// and two servers joined to nothing. No position set by hand.
    const HUB: [&str; 3] = ["Lumieres", "Spatialisation", "Plancher"];
    const ALONE: [&str; 2] = ["Capteurs", "Projection"];

    fn a_hub_and_two_alone(h: &mut Harness) {
        for (k, name) in HUB.iter().chain(ALONE.iter()).enumerate() {
            let id = declared_server(
                h,
                5801 + k as u16,
                Some(name),
                serde_json::json!({"CLIENTS": []}),
            );
            if k < HUB.len() {
                let reply = serde_json::json!({"CLIENTS": [
                    {"IP": "127.0.0.1", "PORT": 50001 + k, "NAME": APP_NAME}
                ]});
                h.events
                    .send(peers_read(id, Duration::ZERO, reply, Some(0)))
                    .unwrap();
            }
        }
        h.frame(Vec::new());
    }

    /// The centre of the node whose title is `title`, on screen: the box or chip it is drawn in,
    /// or, for a peer's dot, the title itself.
    fn node_centre(nodes: &[egui::Rect], texts: &[MapText], title: &str) -> egui::Pos2 {
        let t = texts
            .iter()
            .find(|t| t.shown == title)
            .unwrap_or_else(|| panic!("{title} drawn"));
        nodes
            .iter()
            .find(|r| r.contains_rect(t.rect))
            .map_or(t.rect.center(), |r| r.center())
    }

    /// The largest angle, in degrees, between two consecutive neighbours seen from `centre`.
    fn largest_gap(centre: egui::Pos2, neighbours: &[egui::Pos2]) -> f32 {
        let mut angles: Vec<f32> = neighbours
            .iter()
            .map(|p| (p.y - centre.y).atan2(p.x - centre.x).to_degrees())
            .collect();
        angles.sort_by(f32::total_cmp);
        let n = angles.len();
        (0..n)
            .map(|i| {
                let next = if i + 1 < n {
                    angles[i + 1]
                } else {
                    angles[0] + 360.0
                };
                next - angles[i]
            })
            .fold(0.0, f32::max)
    }

    /// The spread of `points` on their short principal axis over their spread on the long one:
    /// the square root of the ratio of the two eigenvalues of their covariance. 1 for points
    /// spread alike every way, 0 for points on a line.
    fn axis_ratio(points: &[egui::Pos2]) -> f32 {
        let n = points.len() as f32;
        let mean = points.iter().fold(egui::Vec2::ZERO, |a, p| a + p.to_vec2()) / n;
        let (mut xx, mut yy, mut xy) = (0.0f32, 0.0f32, 0.0f32);
        for p in points {
            let d = p.to_vec2() - mean;
            xx += d.x * d.x;
            yy += d.y * d.y;
            xy += d.x * d.y;
        }
        let (xx, yy, xy) = (xx / n, yy / n, xy / n);
        let mid = (xx + yy) / 2.0;
        let root = (((xx - yy) / 2.0).powi(2) + xy * xy).sqrt();
        let (big, small) = (mid + root, (mid - root).max(0.0));
        if big <= 0.0 {
            0.0
        } else {
            (small / big).sqrt()
        }
    }

    /// The largest gap between two consecutive neighbours of a node of `k` neighbours, three or
    /// more, at most `360 / k + 30` degrees (decision of 2026-11-14).
    fn gap_bound(k: usize) -> f32 {
        360.0 / k as f32 + 30.0
    }

    /// The spread of the largest connected part on its short axis over its long one, at least.
    const AXIS_RATIO_MIN: f32 = 0.6;

    /// The setup seen after Release on 2026-11-14, a centre of three neighbours and two nodes
    /// joined to nothing, in 1600 by 1000 and 1100 by 700. Around the centre, its neighbours
    /// spread all around it: the largest gap between two of them, seen from it, within
    /// `gap_bound(3)`, 150 degrees; the connected part not flattened on one axis: its spread on
    /// its short axis at least `AXIS_RATIO_MIN` of its spread on its long one. The setup drew
    /// them on one line, the two alone in the bottom corners, the middle empty: a gap of 188
    /// and a ratio of 0.04 there.
    #[test]
    fn a_centre_and_its_neighbours_spread_around_it_not_on_a_line() {
        for size in [egui::vec2(1600.0, 1000.0), egui::vec2(1100.0, 700.0)] {
            let mut h = harness();
            h.size = size;
            a_hub_and_two_alone(&mut h);
            let (_, nodes, texts) = fitted_map(&mut h, size);
            let hub = node_centre(&nodes, &texts, APP_NAME);
            let around: Vec<egui::Pos2> =
                HUB.iter().map(|n| node_centre(&nodes, &texts, n)).collect();
            let gap = largest_gap(hub, &around);
            println!("MAP largest gap around a centre of 3, canvas {size:?}: {gap:.1} degrees");
            assert!(
                gap <= gap_bound(HUB.len()),
                "{size:?}: the largest gap around the centre is {gap:.1} degrees, at most {}",
                gap_bound(HUB.len())
            );
            let mut part = around.clone();
            part.push(hub);
            let ratio = axis_ratio(&part);
            assert!(
                ratio >= AXIS_RATIO_MIN,
                "{size:?}: short axis over long axis {ratio:.3}, at least {AXIS_RATIO_MIN}"
            );
            for alone in ALONE {
                node_centre(&nodes, &texts, alone);
            }
        }
    }

    /// One node for one server, seen once. Met on screen on 2026-11-14: with positions set by
    /// hand, Plancher drawn twice, two like boxes overlapping, one with its edge; after Release,
    /// once. Not two nodes: the model and the boxes held one. The second was the node's tooltip,
    /// shown under the pointer resting on the node just dragged, repeating its title and every
    /// line of its box; after Release the pointer rests on the button. Here a server entered by
    /// hand, declaring its name, is given a position in the config, drawn, then dragged and the
    /// pointer left on it: its name and its address are drawn once, and one box.
    #[test]
    fn a_server_moved_by_hand_is_drawn_once() {
        let size = egui::vec2(1600.0, 1000.0);
        let mut config = Config::default();
        config.set_map_position("server 127.0.0.1:5803", egui::vec2(0.3, 0.3));
        let mut h = harness_with(config);
        h.size = size;
        five_servers_and_a_udp_source(&mut h);
        // Counted outside the server list, which names the entry by its address: on the map and
        // over it, tooltips included.
        let once = |h: &Harness, out: &egui::FullOutput, when: &str| {
            let list = egui::PanelState::load(&h.ctx, egui::Id::new("servers"))
                .unwrap()
                .outer_rect;
            let count = |text: &str| {
                shown_texts(out)
                    .iter()
                    .filter(|(t, r, _)| t == text && !list.contains_rect(*r))
                    .count()
            };
            assert_eq!(count("Plancher"), 1, "{when}: Plancher drawn once");
            assert_eq!(count("127.0.0.1:5803"), 1, "{when}: its address drawn once");
            let (_, nodes, _) = drawn_map(h, out);
            assert_eq!(nodes.len(), 6, "{when}: one box a node");
        };
        fitted_map(&mut h, size);
        let out = h.frame_at(10.0, Vec::new());
        once(&h, &out, "placed from the config");

        let start = map_place(&h, &out, "Plancher").center();
        let end = start + egui::vec2(120.0, -90.0);
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        h.frame_at(10.1, vec![egui::Event::PointerMoved(start)]);
        h.frame_at(10.2, vec![press(start, true)]);
        for (k, t) in [(1.0, 10.3), (2.0, 10.4), (3.0, 10.5)] {
            h.frame_at(
                t,
                vec![egui::Event::PointerMoved(start + (end - start) * k / 3.0)],
            );
        }
        h.frame_at(10.6, vec![press(end, false)]);
        // The hand at rest on the node, as it is once it lets go: a pixel moved, time passing.
        h.frame_at(
            10.7,
            vec![egui::Event::PointerMoved(end + egui::vec2(1.0, 0.0))],
        );
        for t in [11.5, 12.5, 13.0] {
            let out = h.frame_at(t, Vec::new());
            once(
                &h,
                &out,
                &format!("dragged, the pointer resting on it at {t} s"),
            );
        }
    }

    /// A node's hover gives what its box does not show whole, and nothing it shows: a reading of
    /// peers failed since the last one, "not read since: answered HTTP 500" in the box, is whole
    /// on hover, its address included, and the node's name is not repeated there.
    #[test]
    fn a_node_hover_gives_what_its_box_does_not_show() {
        let size = egui::vec2(1600.0, 1000.0);
        let mut h = harness();
        h.size = size;
        let ids = five_servers_and_a_udp_source(&mut h);
        let reason = "http://127.0.0.1:5804/?PEERS answered HTTP 500";
        h.events
            .send(Event::Peers {
                server_id: ids[3],
                at: Instant::now(),
                result: Err(reason.to_owned()),
            })
            .unwrap();
        fitted_map(&mut h, size);
        let out = h.frame_at(10.0, Vec::new());
        let title = map_place(&h, &out, "Capteurs");
        h.frame_at(10.1, vec![egui::Event::PointerMoved(title.center())]);
        h.frame_at(
            10.2,
            vec![egui::Event::PointerMoved(
                title.center() + egui::vec2(1.0, 0.0),
            )],
        );
        h.frame_at(11.5, Vec::new());
        let out = h.frame_at(12.5, Vec::new());
        // Outside the server list, which names it too.
        let list = egui::PanelState::load(&h.ctx, egui::Id::new("servers"))
            .unwrap()
            .outer_rect;
        let drawn: Vec<String> = shown_texts(&out)
            .into_iter()
            .filter(|(_, r, _)| !list.contains_rect(*r))
            .map(|(t, _, _)| t)
            .collect();
        let whole = format!("not read since: {reason}");
        assert!(
            drawn.contains(&whole),
            "the whole reason on hover: {drawn:?}"
        );
        assert_eq!(
            drawn.iter().filter(|t| *t == "Capteurs").count(),
            1,
            "its name not repeated on hover"
        );
    }

    /// CLAUDE.md law 2 beyond the map: a server entered by hand, listed under its address, whose
    /// `HOST_INFO` declares a name, is called by that name in the server list and in the status
    /// bar, its address second, first on hover. One that declares none keeps its address.
    #[test]
    fn the_declared_name_is_used_in_the_list_and_the_status_bar() {
        let mut h = harness();
        declared_server(&mut h, 5805, None, serde_json::json!({"CLIENTS": []}));
        let id = declared_server(
            &mut h,
            5803,
            Some("Plancher"),
            serde_json::json!({"CLIENTS": []}),
        );
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        h.frame_at(10.0, Vec::new());
        let out = h.frame_at(10.1, Vec::new());
        let panel = |name: &str| {
            egui::PanelState::load(&h.ctx, egui::Id::new(name))
                .unwrap()
                .outer_rect
        };
        let (list, bar) = (panel("servers"), panel("status"));
        let in_rect = |area: egui::Rect| -> Vec<(String, egui::Rect)> {
            shown_texts(&out)
                .into_iter()
                .filter(|(_, r, _)| area.contains_rect(*r))
                .map(|(t, r, _)| (t, r))
                .collect()
        };
        let listed: Vec<String> = in_rect(list).into_iter().map(|(t, _)| t).collect();
        assert!(
            listed.iter().any(|t| t == "Plancher"),
            "the list: {listed:?}"
        );
        assert!(
            !listed.iter().any(|t| t == "127.0.0.1:5803"),
            "not its address: {listed:?}"
        );
        assert!(
            listed.iter().any(|t| t == "127.0.0.1:5805"),
            "no name declared: {listed:?}"
        );
        let barred: Vec<String> = in_rect(bar).into_iter().map(|(t, _)| t).collect();
        assert!(
            barred.iter().any(|t| t == "Plancher"),
            "the status bar: {barred:?}"
        );

        // Its address on hover of its row, first.
        let row = in_rect(list)
            .into_iter()
            .find(|(t, _)| t == "Plancher")
            .map(|(_, r)| r)
            .unwrap();
        h.frame_at(11.0, vec![egui::Event::PointerMoved(row.center())]);
        h.frame_at(
            11.1,
            vec![egui::Event::PointerMoved(
                row.center() + egui::vec2(1.0, 0.0),
            )],
        );
        h.frame_at(12.5, Vec::new());
        let out = h.frame_at(13.0, Vec::new());
        // What the hover brought, wherever drawn: what is there now and was not before. The OSC
        // destination, "127.0.0.1:5803 UDP", was there before.
        let before: Vec<String> = in_rect(egui::Rect::EVERYTHING)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        let tip: Vec<String> = shown_texts(&out)
            .into_iter()
            .map(|(t, _, _)| t)
            .filter(|t| !before.contains(t))
            .collect();
        assert!(
            tip.iter().any(|t| t.starts_with("127.0.0.1:5803")),
            "its address on hover: {tip:?}"
        );
    }

    /// Where on screen the map draws `text`, once.
    fn map_place(h: &Harness, out: &egui::FullOutput, text: &str) -> egui::Rect {
        let (_, _, texts) = drawn_map(h, out);
        let found: Vec<egui::Rect> = texts
            .iter()
            .filter(|t| t.shown == text)
            .map(|t| t.rect)
            .collect();
        assert_eq!(found.len(), 1, "{text:?} drawn once on the map");
        found[0]
    }

    /// A point of the screen in the map's own coordinates, through the part of the map in view.
    fn in_map(h: &Harness, canvas: egui::Rect, p: egui::Pos2) -> egui::Pos2 {
        let scene = h.app.view.map_scene.unwrap();
        let scale = (canvas.size() / scene.size()).min_elem();
        scene.center() + (p - canvas.center()) / scale
    }

    /// A click at `p` at time `t`, in seconds: pressed, released, the pointer then gone.
    fn click_at(h: &mut Harness, p: egui::Pos2, t: f64) -> egui::FullOutput {
        h.frame_at(t, vec![egui::Event::PointerMoved(p)]);
        for (dt, pressed) in [(0.01, true), (0.02, false)] {
            h.frame_at(
                t + dt,
                vec![egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                }],
            );
        }
        h.frame_at(t + 0.03, Vec::new())
    }

    /// PRD 9.10 as amended on 2026-11-14: a node dragged keeps the place it was put, in the
    /// map's coordinates, and after a relaunch, from the config written and read again, it is
    /// at the same place. Its position is kept under the server's address. Release lets go of
    /// it, and the config keeps none.
    #[test]
    fn a_node_moved_by_hand_keeps_its_place_across_a_relaunch() {
        let size = egui::vec2(1600.0, 1000.0);
        let mut h = harness();
        h.size = size;
        five_servers_and_a_udp_source(&mut h);
        let (canvas, _, _) = fitted_map(&mut h, size);
        let out = h.frame_at(10.0, Vec::new());
        let start = map_place(&h, &out, "Capteurs").center();
        let before = in_map(&h, canvas, start);
        let drag = egui::vec2(-120.0, 90.0);
        h.frame_at(10.1, vec![egui::Event::PointerMoved(start)]);
        h.frame_at(
            10.2,
            vec![egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            }],
        );
        for (k, t) in [(1.0, 10.3), (2.0, 10.4), (3.0, 10.5)] {
            h.frame_at(t, vec![egui::Event::PointerMoved(start + drag * k / 3.0)]);
        }
        h.frame_at(
            10.6,
            vec![egui::Event::PointerButton {
                pos: start + drag,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );
        let out = h.frame_at(10.7, vec![egui::Event::PointerGone]);
        let moved = in_map(&h, canvas, map_place(&h, &out, "Capteurs").center());
        let scale = (canvas.size() / h.app.view.map_scene.unwrap().size()).min_elem();
        assert!(
            (moved - (before + drag / scale)).length() < 1.0,
            "where it was put: {before:?} moved by {drag:?} is {moved:?}"
        );
        assert_eq!(
            h.app
                .config
                .map_positions
                .iter()
                .map(|p| p.node.as_str())
                .collect::<Vec<_>>(),
            ["server 127.0.0.1:5804"]
        );

        // A relaunch: the config written, read again, the same servers.
        let dir = std::env::temp_dir().join(format!("oscq-map-{}", std::process::id()));
        let path = config::config_path(&dir);
        config::write_atomic(&path, &h.app.config.to_bytes()).unwrap();
        let (read, warning) = Config::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(warning, None);
        let mut h = harness_with(read);
        h.size = size;
        five_servers_and_a_udp_source(&mut h);
        let (canvas, _, _) = fitted_map(&mut h, size);
        let out = h.frame_at(10.0, Vec::new());
        let again = in_map(&h, canvas, map_place(&h, &out, "Capteurs").center());
        assert!(
            (again - moved).length() < 1.0,
            "after a relaunch, at {again:?}, where it was put, {moved:?}"
        );

        // Release, beside Fit, lets go: the placement places it again, the config keeps nothing.
        let button = shown_texts(&out)
            .into_iter()
            .find(|(t, _, _)| t == "Release")
            .map(|(_, r, _)| r)
            .expect("Release drawn");
        click_at(&mut h, button.center(), 11.0);
        assert!(
            h.app.config.map_positions.is_empty(),
            "the config keeps none"
        );
        let (canvas, _, _) = fitted_map(&mut h, size);
        let out = h.frame_at(12.0, Vec::new());
        let released = in_map(&h, canvas, map_place(&h, &out, "Capteurs").center());
        assert!((released - again).length() > 1.0, "placed again, not held");
    }

    /// A manual entry removed takes its position on the map with it, as it takes its OSC port.
    #[test]
    fn a_removed_manual_entry_takes_its_map_position_with_it() {
        let mut config = Config::default();
        config.set_map_position("server 127.0.0.1:5801", egui::vec2(0.2, 0.3));
        config.set_map_position("client Max@10.0.0.9", egui::vec2(0.4, 0.5));
        let mut h = harness_with(config);
        let id = declared_server(
            &mut h,
            5801,
            Some("Lumieres"),
            serde_json::json!({"CLIENTS": []}),
        );
        h.app.act(&h.ctx.clone(), Action::RemoveManual(id));
        let kept: Vec<&str> = h
            .app
            .config
            .map_positions
            .iter()
            .map(|p| p.node.as_str())
            .collect();
        assert_eq!(kept, ["client Max@10.0.0.9"]);
    }

    /// PRD 9.10 as amended on 2026-11-14: a click lights a node, its edges and its neighbours,
    /// the rest dimmed, at once; a second click puts it out, and so does Escape. A click on a
    /// node that is not a known server lights it and selects nothing.
    #[test]
    fn a_click_lights_a_node_its_edges_and_neighbours_and_a_second_puts_it_out() {
        let size = egui::vec2(1600.0, 1000.0);
        let mut h = harness();
        h.size = size;
        five_servers_and_a_udp_source(&mut h);
        fitted_map(&mut h, size);
        let full = h.ctx.global_style().visuals.strong_text_color();
        let dim = full.gamma_multiply(map::DIMMED);
        let colours = |h: &Harness, out: &egui::FullOutput| -> Vec<(String, Color32)> {
            let (_, _, texts) = drawn_map(h, out);
            DECLARED
                .iter()
                .chain(["UDP source", "127.0.0.1:5805"].iter())
                .map(|n| {
                    let t = texts.iter().find(|t| t.shown == *n).unwrap();
                    ((*n).to_owned(), t.colour)
                })
                .collect()
        };
        let edges = |out: &egui::FullOutput| -> (usize, usize) {
            let lit = drawn_edges(out).segments.len();
            let mut dimmed = 0;
            fn walk(shape: &egui::Shape, dimmed: &mut usize) {
                match shape {
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, dimmed)),
                    egui::Shape::LineSegment { stroke, .. }
                        if EDGE_COLOURS
                            .iter()
                            .any(|c| c.gamma_multiply(map::DIMMED) == stroke.color) =>
                    {
                        *dimmed += 1
                    }
                    _ => {}
                }
            }
            for c in &out.shapes {
                walk(&c.shape, &mut dimmed);
            }
            (lit, dimmed)
        };
        let out = h.frame_at(20.0, Vec::new());
        assert!(
            colours(&h, &out).iter().all(|(_, c)| *c == full),
            "nothing lit"
        );
        let (all_edges, none) = edges(&out);
        assert_eq!(none, 0);
        let selected = h.app.state.selected;

        // Spatialisation: lit with Lumieres, its one neighbour, and their edge.
        let p = map_place(&h, &out, "Spatialisation").center();
        click_at(&mut h, p, 21.0);
        let out = h.frame_at(21.5, Vec::new());
        let lit: Vec<String> = colours(&h, &out)
            .into_iter()
            .filter(|(_, c)| *c == full)
            .map(|(n, _)| n)
            .collect();
        assert_eq!(lit, ["Lumieres", "Spatialisation"]);
        assert!(
            colours(&h, &out)
                .iter()
                .all(|(_, c)| *c == full || *c == dim),
            "the rest dimmed"
        );
        let (on, off) = edges(&out);
        assert!(
            on >= 3 && off > 0 && on + off == all_edges,
            "{on} lit, {off} dimmed"
        );

        // A second click, later than a double click: out.
        click_at(&mut h, p, 23.0);
        let out = h.frame_at(23.5, Vec::new());
        assert!(colours(&h, &out).iter().all(|(_, c)| *c == full), "out");

        // The UDP source: lit with Lumieres; nothing selected for it; Escape puts it out.
        let before = h.app.state.selected;
        let udp = map_place(&h, &out, "UDP source").center();
        click_at(&mut h, udp, 25.0);
        let out = h.frame_at(25.5, Vec::new());
        let lit: Vec<String> = colours(&h, &out)
            .into_iter()
            .filter(|(_, c)| *c == full)
            .map(|(n, _)| n)
            .collect();
        assert_eq!(lit, ["Lumieres", "UDP source"]);
        assert_eq!(h.app.state.selected, before, "a UDP source selects nothing");
        h.frame_at(
            26.0,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        let out = h.frame_at(26.5, Vec::new());
        assert!(
            colours(&h, &out).iter().all(|(_, c)| *c == full),
            "Escape: out"
        );
        let _ = selected;
    }

    /// PRD 9.10 as amended on 2026-11-14: a click on a server's node selects that server for the
    /// whole window, as the list does: the pinned panel shows its pinned methods. A double click
    /// does the same and opens its tree, at its root.
    #[test]
    fn a_click_on_a_server_node_selects_it_and_a_double_click_opens_its_tree() {
        let size = egui::vec2(1600.0, 1000.0);
        let mut config = Config::default();
        config
            .pinned_paths
            .insert("127.0.0.1:5801".into(), vec!["/lum".into()]);
        config
            .pinned_paths
            .insert("127.0.0.1:5804".into(), vec!["/cap".into()]);
        let mut h = harness_with(config);
        h.size = size;
        let ids = five_servers_and_a_udp_source(&mut h);
        h.app.act(&h.ctx.clone(), Action::SelectServer(ids[0]));
        h.app.view.prefix = "/somewhere".into();
        fitted_map(&mut h, size);
        let right = |h: &Harness, out: &egui::FullOutput| -> Vec<String> {
            let pane = egui::PanelState::load(&h.ctx, egui::Id::new("work"))
                .unwrap()
                .outer_rect;
            shown_texts(out)
                .into_iter()
                .filter(|(_, r, _)| pane.contains_rect(*r))
                .map(|(t, _, _)| t)
                .collect()
        };
        let out = h.frame_at(30.0, Vec::new());
        assert!(right(&h, &out).iter().any(|t| t == "/lum"));

        let capteurs = map_place(&h, &out, "Capteurs").center();
        click_at(&mut h, capteurs, 31.0);
        let out = h.frame_at(31.5, Vec::new());
        assert_eq!(h.app.state.selected, Some(ids[3]), "Capteurs selected");
        assert_eq!(h.app.view.tab, Tab::Map, "a click stays on the map");
        let pinned = right(&h, &out);
        assert!(pinned.iter().any(|t| t == "/cap"), "{pinned:?}");
        assert!(!pinned.iter().any(|t| t == "/lum"), "{pinned:?}");

        // A double click on Lumieres: selected, and its tree at its root.
        let lumieres = map_place(&h, &out, "Lumieres").center();
        click_at(&mut h, lumieres, 33.0);
        click_at(&mut h, lumieres, 33.1);
        h.frame_at(33.6, Vec::new());
        assert_eq!(h.app.state.selected, Some(ids[0]));
        assert_eq!(h.app.view.tab, Tab::Tree, "the tree opened");
        assert_eq!(h.app.view.prefix, "", "at its root");
    }

    /// The maps of two and three servers of the tests above do not lose what they drew before
    /// the compact map: at 1600 by 1000 every text they drew on `main` at `5161db3`, measured
    /// then, is drawn, readable. In the default window, where they drew no text at all then,
    /// every server's name is drawn, readable, inside the canvas.
    #[test]
    fn two_and_three_servers_keep_what_they_drew() {
        let two = |h: &mut Harness| {
            let a = peer_server(h, "Declares", "10.0.0.1", 5000, true, ONE_METHOD);
            let b = peer_server(h, "Silent", "10.0.0.2", 5000, false, ONE_METHOD);
            for id in [a, b] {
                h.events
                    .send(peers_read(id, Duration::ZERO, max_listening_to_a(), None))
                    .unwrap();
            }
        };
        let three = |h: &mut Harness| {
            let hub = peer_server(h, "Hub", "10.0.0.1", 5000, true, ONE_METHOD);
            peer_server(h, "Twin", "10.0.0.2", 5000, true, ONE_METHOD);
            peer_server(h, "Twin", "10.0.0.3", 5000, true, ONE_METHOD);
            h.events
                .send(peers_read(
                    hub,
                    Duration::ZERO,
                    serde_json::json!({"CLIENTS": [{"IP": "10.0.0.2", "PORT": 40001, "NAME": "Twin"}]}),
                    None,
                ))
                .unwrap();
        };
        type Setup<'a> = &'a dyn Fn(&mut Harness);
        let cases: [(&str, Setup, &[&str], &[&str]); 2] = [
            (
                "two",
                &two,
                &["Declares", "Silent"],
                &[
                    "Declares",
                    "10.0.0.1:5000",
                    "connected",
                    "1 client, no UDP source",
                    "read 0 s ago",
                    "Silent",
                    "10.0.0.2:5000",
                    "connected",
                    "does not publish its peers",
                    "Max",
                    "10.0.0.9",
                    "4 packets",
                ],
            ),
            (
                "three",
                &three,
                &["Hub", "Twin", "Twin"],
                &[
                    "Hub",
                    "10.0.0.1:5000",
                    "connected",
                    "1 client, no UDP source",
                    "read 0 s ago",
                    "Twin",
                    "10.0.0.2:5000",
                    "connected",
                    "peers not read yet",
                    "Twin",
                    "10.0.0.3:5000",
                    "connected",
                    "peers not read yet",
                    "Twin",
                    "10.0.0.2",
                    // Elided in the node's box, whole in the edge's label and on hover: the
                    // typefaces of 2026-11-17 are about a tenth wider than the ones before.
                    "name of 2 known servers: not mat\u{2026}",
                    "ambiguous: name of 2 known servers: not matched",
                ],
            ),
        ];
        for (name, setup, servers, before) in cases {
            let mut h = harness();
            setup(&mut h);
            let (_, _, texts) = fitted_map(&mut h, egui::vec2(1600.0, 1000.0));
            let mut drawn: Vec<&str> = texts.iter().map(|t| t.shown.as_str()).collect();
            let mut expected = before.to_vec();
            drawn.sort_unstable();
            expected.sort_unstable();
            assert_eq!(drawn, expected, "{name} at 1600 by 1000");
            assert!(texts.iter().all(|t| t.size >= map::READABLE - 0.01));

            let mut h = harness();
            setup(&mut h);
            let (canvas, _, texts) = fitted_map(&mut h, egui::vec2(1100.0, 700.0));
            for server in servers {
                assert!(
                    texts.iter().any(|t| t.shown == *server
                        && t.size >= map::READABLE - 0.01
                        && canvas.contains_rect(t.rect)),
                    "{name} in the default window: {server} drawn readable, {texts:?}"
                );
            }
            assert!(texts.iter().all(|t| t.size >= map::READABLE - 0.01));
        }
    }

    /// M7: a server connected to itself. A client under the server's own name is drawn as a
    /// loop on that one node, not dropped.
    #[test]
    fn a_server_connected_to_itself_is_drawn_with_a_loop() {
        let mut h = harness();
        let id = peer_server(&mut h, "Narcissus", "10.0.0.1", 5000, true, ONE_METHOD);
        h.events
            .send(peers_read(
                id,
                Duration::ZERO,
                serde_json::json!({"CLIENTS": [
                    {"IP": "10.0.0.1", "PORT": 40001, "NAME": "Narcissus", "PACKETS": 3}
                ]}),
                None,
            ))
            .unwrap();
        h.app.view.tab = Tab::Map;
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        let node = centre_place(&h, &out, "Narcissus");
        let edges = drawn_edges(&out);
        assert!(
            edges.segments.is_empty(),
            "no straight edge: {:?}",
            edges.segments
        );
        let [(centre, radius, colour)] = edges.loops[..] else {
            panic!("one loop: {:?}", edges.loops)
        };
        assert_eq!(colour, map::EDGE_CLIENT);
        assert!(radius > 4.0, "a loop one can see, radius {radius}");
        // On the node itself: over its title, within its width.
        assert!(
            centre.y < node.min.y
                && node.min.y - centre.y < 40.0
                && centre.x > node.min.x
                && centre.x - node.min.x < 220.0,
            "the loop at {centre:?} is on the node titled at {node:?}"
        );
        centre_place(&h, &out, "3 packets");
        let texts: Vec<String> = centre_texts(&h, &out).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            texts.iter().filter(|t| *t == "Narcissus").count(),
            1,
            "one node, no second one for the client: {texts:?}"
        );
    }

    /// M7: two servers sharing one name. A client under that name is matched to neither: its
    /// edge is drawn as ambiguous, in its own line and colour, starts from a node of the
    /// client's own, and says what makes it ambiguous.
    #[test]
    fn a_name_two_servers_share_draws_an_ambiguous_edge_that_says_so() {
        let mut h = harness();
        h.size = MAP_WINDOW;
        let hub = peer_server(&mut h, "Hub", "10.0.0.1", 5000, true, ONE_METHOD);
        peer_server(&mut h, "Twin", "10.0.0.2", 5000, true, ONE_METHOD);
        peer_server(&mut h, "Twin", "10.0.0.3", 5000, true, ONE_METHOD);
        h.events
            .send(peers_read(
                hub,
                Duration::ZERO,
                serde_json::json!({"CLIENTS": [{"IP": "10.0.0.2", "PORT": 40001, "NAME": "Twin"}]}),
                None,
            ))
            .unwrap();
        h.app.view.tab = Tab::Map;
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        let edges = drawn_edges(&out);
        assert!(edges.loops.is_empty());
        assert!(
            edges.of(map::EDGE_CLIENT).is_empty(),
            "not drawn as a matched client: {:?}",
            edges.segments
        );
        let dashes = edges.of(map::EDGE_AMBIGUOUS);
        assert_eq!(
            dashes.len(),
            edges.segments.len(),
            "one edge, the ambiguous one"
        );
        assert!(dashes.len() > 4, "in dashes: {} segments", dashes.len());
        centre_place(&h, &out, "ambiguous: name of 2 known servers: not matched");
        // It starts from the client's own node, the one that says it is not matched, and from
        // neither of the two servers of that name. The node's line does not hold in the box
        // since the typefaces changed on 2026-11-17: Space Grotesk is about a tenth wider than
        // the font before it, and the line needs 206 px of the 192 the box gives. It is drawn
        // elided, with its whole text on hover, proved below.
        let own = centre_place(&h, &out, "name of 2 known servers: not mat\u{2026}");
        // The whole line on hover, since the box elided it: the window shows all of it or says
        // where the rest is, it never drops it (PRD 9.10).
        {
            // As `a_node_hover_gives_what_its_box_does_not_show` does it: the pointer moved,
            // then frames at later times, or the tooltip is not up yet.
            let at = own.center();
            h.frame_at(10.1, vec![egui::Event::PointerMoved(at)]);
            h.frame_at(
                10.2,
                vec![egui::Event::PointerMoved(at + egui::vec2(1.0, 0.0))],
            );
            h.frame_at(11.5, Vec::new());
            let hovered = h.frame_at(12.5, Vec::new());
            assert!(
                shown_texts(&hovered)
                    .iter()
                    .any(|(t, _, _)| t == "name of 2 known servers: not matched"),
                "the whole line on hover: {:?}",
                shown_texts(&hovered)
                    .iter()
                    .map(|(t, _, _)| t.clone())
                    .collect::<Vec<_>>()
            );
        }
        let titles: Vec<egui::Rect> = centre_texts(&h, &out)
            .into_iter()
            .filter(|(t, _)| t == "Twin")
            .map(|(_, r)| r)
            .collect();
        assert_eq!(titles.len(), 3, "the two servers and the client");
        let (from, head) = edges.ends(map::EDGE_AMBIGUOUS);
        let distance = |r: &egui::Rect| r.distance_to_pos(from);
        let nearest = titles
            .iter()
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .unwrap();
        assert!(
            (nearest.center().x - own.center().x).abs() < 120.0
                && own.min.y > nearest.max.y
                && own.min.y - nearest.max.y < 60.0,
            "the edge starts at the node titled at {nearest:?}, which is the client's own, \
             labelled at {own:?}"
        );
        let hub_node = centre_place(&h, &out, "Hub");
        assert!(
            hub_node.expand(80.0).distance_to_pos(head) < 40.0,
            "its head at {head:?} is on Hub at {hub_node:?}"
        );
    }

    /// M7: a reading older than three poll intervals is marked stale, in the node's words and
    /// in the edge's colour, and not before. Three intervals, not a number of seconds: a
    /// longer interval keeps the same reading current.
    #[test]
    fn a_reading_older_than_three_intervals_is_marked_stale() {
        let seen = |poll_ms: u64, age: Duration| {
            let mut h = harness_with(Config {
                peers_poll_ms: poll_ms,
                ..Config::default()
            });
            let id = peer_server(&mut h, "S", "10.0.0.1", 5000, true, ONE_METHOD);
            h.events
                .send(peers_read(id, age, max_listening_to_a(), None))
                .unwrap();
            h.app.view.tab = Tab::Map;
            h.frame(Vec::new());
            let out = h.frame(Vec::new());
            let texts: Vec<String> = centre_texts(&h, &out).into_iter().map(|(t, _)| t).collect();
            let edges = drawn_edges(&out);
            assert_eq!(edges.segments.len(), 3, "the one edge is drawn either way");
            (
                texts
                    .into_iter()
                    .find(|t| t.starts_with("read ") || t.starts_with("stale: "))
                    .unwrap(),
                edges.segments[0].1,
            )
        };
        // 2 s intervals: stale past 6 s.
        assert_eq!(
            seen(2000, Duration::from_secs(5)),
            ("read 5 s ago".to_owned(), map::EDGE_CLIENT)
        );
        assert_eq!(
            seen(2000, Duration::from_secs(7)),
            ("stale: read 7 s ago".to_owned(), map::EDGE_STALE)
        );
        // 5 s intervals: the same 7 s are within three of them.
        assert_eq!(
            seen(5000, Duration::from_secs(7)),
            ("read 7 s ago".to_owned(), map::EDGE_CLIENT)
        );
        assert_eq!(
            seen(5000, Duration::from_secs(16)),
            ("stale: read 16 s ago".to_owned(), map::EDGE_STALE)
        );
    }

    /// M7 and PRD 10: zero idle repaints with the map tab not visible, one per poll interval
    /// with it visible, and no more. The timer that reads `?PEERS` runs only while the map is
    /// the tab in view: behind another tab nothing asks for a frame and nothing is asked of
    /// any server, however long the window rests. On the map, every server is asked when the
    /// tab opens, then once per interval, quietly, and never again before it has answered.
    #[test]
    fn the_peers_timer_runs_only_while_the_map_is_shown() {
        let mut h = harness();
        let a = peer_server(&mut h, "A", "10.0.0.1", 5000, true, ONE_METHOD);
        let b = peer_server(&mut h, "B", "10.0.0.2", 5000, true, ONE_METHOD);
        let answer = |h: &Harness, ids: &[ServerId]| {
            for id in ids {
                h.events
                    .send(peers_read(*id, Duration::ZERO, max_listening_to_a(), None))
                    .unwrap();
            }
        };
        let poll = Duration::from_millis(2000);

        // The tree tab: each server's listeners are read once, aloud, when the tab shows it,
        // A's when it was selected, then B's.
        h.frame(Vec::new());
        h.frame(Vec::new());
        assert_eq!(
            peers_asked(&h.sent()),
            [(a, false), (b, false)],
            "each read once for the tree"
        );
        answer(&h, &[a, b]);
        let (_, t, _) = h.frames_until_idle(100.0, &[]);
        for later in [1.0, 2.0, 2.5, 60.0, 600.0] {
            let out = h.frame_at(t + later, Vec::new());
            assert_eq!(
                idle_delay(&out),
                Duration::MAX,
                "the tree tab at rest asks for no frame, {later} s on"
            );
        }
        assert_eq!(
            peers_asked(&h.sent()),
            [],
            "and asks no server for anything"
        );

        // The map tab opens: every server at once, aloud.
        let out = h.frame_at(t + 700.0, Vec::new());
        click(&mut h, place(&out, "MAP"), egui::PointerButton::Primary);
        assert_eq!(h.app.view.tab, Tab::Map);
        let mut asked = peers_asked(&h.sent());
        asked.sort();
        assert_eq!(asked, [(a, false), (b, false)], "both, when the tab opens");
        // The frames egui asks for after the click's input, before the window rests.
        let mut settle = h.ctx.input(|i| i.time);
        for _ in 0..10 {
            settle += 1.0 / 60.0;
            if idle_delay(&h.frame_at(settle, Vec::new())) > Duration::ZERO {
                break;
            }
        }
        assert_eq!(peers_asked(&h.sent()), [], "nothing more while it settles");

        // Its timer: one frame per interval, each asking both servers quietly, once they have
        // answered the reading before.
        answer(&h, &[a, b]);
        let t0 = 2000.0;
        let out = h.frame_at(t0, Vec::new());
        let delay = idle_delay(&out);
        assert!(
            delay > Duration::ZERO && delay <= poll,
            "the map asks for its next frame within the interval: {delay:?}"
        );
        let mut asked = peers_asked(&h.sent());
        asked.sort();
        assert_eq!(
            asked,
            [(a, true), (b, true)],
            "the timer's reading is quiet"
        );
        // Woken early, by input: nothing is asked before the interval is over.
        let out = h.frame_at(t0 + 0.5, Vec::new());
        assert_eq!(peers_asked(&h.sent()), []);
        // egui asks one predicted frame early, a sixtieth of a second here.
        let delay = idle_delay(&out).as_secs_f64();
        assert!(
            (delay - (1.5 - 1.0 / 60.0)).abs() < 0.001,
            "the rest of the interval: {delay}"
        );
        // The interval over, and no answer: no server is asked twice.
        let out = h.frame_at(t0 + 2.0, Vec::new());
        assert_eq!(
            peers_asked(&h.sent()),
            [],
            "not asked again before it answers"
        );
        assert!(idle_delay(&out) <= poll);
        // Ten seconds of an event loop that runs a frame when one is asked for, at the time
        // egui says, the servers answering each reading: five frames, one per interval, each
        // asked for by the timer and each reading both servers. Counted after a reading, so
        // that the ten seconds hold five intervals and not the ends of six.
        answer(&h, &[a, b]);
        let start = t0 + 4.0 - 1.0 / 60.0;
        let out = h.frame_at(start, Vec::new());
        assert_eq!(
            peers_asked(&h.sent()).len(),
            2,
            "a reading starts the count"
        );
        answer(&h, &[a, b]);
        let (mut now, mut frames, mut readings) = (start + idle_delay(&out).as_secs_f64(), 0, 0);
        while now <= start + 10.0 {
            let out = h.frame_at(now, Vec::new());
            frames += 1;
            for cause in h.ctx.repaint_causes() {
                let cause = cause.to_string();
                assert!(cause.contains("app.rs"), "a frame asked for by {cause}");
            }
            let asked = peers_asked(&h.sent());
            assert!(asked.iter().all(|(_, quiet)| *quiet));
            readings += asked.len();
            answer(&h, &[a, b]);
            let delay = idle_delay(&out);
            assert!(delay > Duration::ZERO && delay <= poll, "{delay:?}");
            now += delay.as_secs_f64();
        }
        assert_eq!(frames, 5, "one frame per poll interval and no more");
        assert_eq!(readings, 10, "each frame reads the two servers");

        // Another tab: the timer stops. The JSON tab's text is laid out apart and asks for a
        // frame once it is ready: the frames are counted from there.
        h.app.view.tab = Tab::Json;
        let end = Instant::now() + Duration::from_secs(10);
        while idle_delay(&h.frame_at(now, Vec::new())) != Duration::MAX
            || h.app.view.json.job.is_some()
        {
            assert!(Instant::now() < end, "the JSON tab never came to rest");
            std::thread::sleep(Duration::from_millis(5));
        }
        h.sent();
        for later in [1.0, 2.0, 4.0, 600.0] {
            let out = h.frame_at(now + later, Vec::new());
            assert_eq!(
                idle_delay(&out),
                Duration::MAX,
                "behind the JSON tab the timer asks for no frame, {later} s on"
            );
        }
        assert_eq!(peers_asked(&h.sent()), [], "and no server is asked");
    }

    /// PRD 9.10: this application is one node of the map, named as itself, with its edge to
    /// each server that lists it; a UDP source is drawn in a line and a colour of its own; a
    /// server that declares its peers and fails to give them says why, and keeps no edge.
    #[test]
    fn the_map_names_this_application_udp_sources_and_failures() {
        let mut h = harness();
        h.size = MAP_WINDOW;
        let ok = peer_server(&mut h, "Answers", "10.0.0.1", 5000, true, ONE_METHOD);
        let fails = peer_server(&mut h, "Fails", "10.0.0.2", 5000, true, ONE_METHOD);
        h.events
            .send(peers_read(
                ok,
                Duration::ZERO,
                serde_json::json!({
                    "CLIENTS": [{"IP": "10.0.0.50", "PORT": 40001, "NAME": APP_NAME}],
                    "SENDERS": [{"IP": "10.0.0.77", "PORT": 9002, "PACKETS": 12}]
                }),
                Some(0),
            ))
            .unwrap();
        h.events
            .send(Event::Peers {
                server_id: fails,
                at: Instant::now(),
                result: Err("http://10.0.0.2:5000/?PEERS answered HTTP 500".into()),
            })
            .unwrap();
        h.app.view.tab = Tab::Map;
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        let this = centre_place(&h, &out, APP_NAME);
        let says = centre_place(&h, &out, "this application");
        assert!(
            says.min.y > this.max.y && says.min.y - this.max.y < 40.0,
            "under its own name"
        );
        centre_place(&h, &out, "1 client, 1 UDP source");
        centre_place(&h, &out, "UDP source");
        centre_place(&h, &out, "10.0.0.77:9002");
        centre_place(&h, &out, "UDP, 12 packets");
        let edges = drawn_edges(&out);
        assert_eq!(
            edges.of(map::EDGE_CLIENT).len(),
            3,
            "this application's edge"
        );
        let dotted = edges.of(map::EDGE_SENDER);
        assert!(
            dotted.len() > 8,
            "the UDP source in short dashes: {}",
            dotted.len()
        );
        let dash = (dotted[0][1] - dotted[0][0]).length();
        assert!(dash < 4.0, "short ones, {dash} long");
        // The failure, on its node, with its reason, whole on screen; the address of the
        // request is on hover, the node saying already which server it is.
        centre_place(&h, &out, "peers not read: answered HTTP 500");
        let model = map::build(
            &h.app.state,
            Instant::now(),
            h.app.config.peers_poll(),
            APP_NAME,
        );
        let node = model.nodes.iter().find(|n| n.title == "Fails").unwrap();
        assert_eq!(
            node.detail,
            ["peers not read: http://10.0.0.2:5000/?PEERS answered HTTP 500"]
        );
        // No edge to or from the server that gave no peers: the two edges drawn are this
        // application's and the UDP source's, both to the server that answered.
        let at = |title: &str| model.nodes.iter().position(|n| n.title == title).unwrap();
        let (fails_at, answers_at) = (at("Fails"), at("Answers"));
        assert_eq!(model.edges.len(), 2);
        for e in &model.edges {
            assert_ne!(e.from, fails_at);
            assert_eq!(e.to, answers_at);
        }
    }

    /// The window on the real network service, which names itself as the application does.
    /// Every refusal a conforming server can cause, through the real service: its reason is
    /// the one the client gives, whole; the status bar's hover draws it whole, once; the log
    /// holds it whole, once, though it was refused twice. The defect of 2026-11-13 is not
    /// reproduced by this: see PITFALLS.md.
    #[test]
    fn every_refusal_a_conforming_server_can_cause_is_shown_and_logged_whole() {
        use oscq_core::peers::{MAX_CLIENTS, MAX_LISTEN, MAX_PEERS_BODY, MAX_SENDERS, MAX_TEXT};
        let cases = logged_peers_failures();
        let names: Vec<&str> = cases.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            names,
            peers_failure_cases()
                .iter()
                .map(|c| c.0)
                .collect::<Vec<_>>()
        );
        for (case, server, asked, reason, lines, shown) in cases {
            let invalid = |what: String| format!("invalid PEERS reply from {server}?PEERS: {what}");
            let expected = match case.as_str() {
                "CLIENTS over its bound" => invalid(format!(
                    "CLIENTS holds {} entries, more than the {MAX_CLIENTS} this client reads",
                    MAX_CLIENTS + 1
                )),
                "SENDERS over its bound" => invalid(format!(
                    "SENDERS holds {} entries, more than the {MAX_SENDERS} this client reads",
                    MAX_SENDERS + 1
                )),
                "LISTEN over its bound" => invalid(format!(
                    "LISTEN holds {} entries, more than the {MAX_LISTEN} this client reads",
                    MAX_LISTEN + 1
                )),
                "NAME over its length" => invalid(format!(
                    "CLIENTS entry 0: NAME is longer than {MAX_TEXT} bytes"
                )),
                "a listened address over its length" => invalid(format!(
                    "CLIENTS entry 0: LISTEN is longer than {MAX_TEXT} bytes"
                )),
                "the reply over its size" => {
                    format!("response from {server}?PEERS is larger than {MAX_PEERS_BODY} bytes")
                }
                other => panic!("no expected reason for {other}"),
            };
            assert_eq!(reason, expected, "{case}: the client's reason");
            assert!(asked >= 2, "{case}: refused twice, asked {asked}");
            assert_eq!(shown, 1, "{case}: drawn whole on hover of the status bar");
            assert_eq!(lines, 1, "{case}: logged whole, once");
        }
    }

    /// Which `PeersError` a server that follows the extension can cause. The match has no
    /// wildcard: a new variant does not compile until it is placed here, and given a case in
    /// [`peers_failure_cases`] if a conforming server can cause it.
    fn conforming_can_cause(e: &oscq_core::PeersError) -> bool {
        use oscq_core::PeersError as E;
        match e {
            // A conforming reply is a JSON object, its depth four: not JSON, too deep, not an
            // object, not a node are of another document.
            E::Document(_) => false,
            // A conforming reply holds the two lists, as lists.
            E::NotPeers | E::NotAList(_) => false,
            // Every entry has an IP and a PORT (PRD 7.6).
            E::InvalidEntry { .. } => false,
            // The extension bounds neither list nor any client's LISTEN.
            E::TooMany { .. } => true,
            // A name and an OSC address have no bound; an address of 1025 bytes is no address.
            E::TooLong { field, .. } => *field != "IP",
        }
    }

    /// One `PeersError` of each shape the parser builds, every list it names included.
    fn every_peers_error() -> Vec<oscq_core::PeersError> {
        use oscq_core::PeersError as E;
        use oscq_core::document::DocumentError as D;
        let not_json = serde_json::from_str::<serde_json::Value>("x").unwrap_err();
        let mut all = vec![
            E::Document(D::NotJson(not_json)),
            E::Document(D::TooDeep),
            E::Document(D::NotAnObject),
            E::Document(D::NotAnAddressSpace),
            E::NotPeers,
        ];
        // A `SENDERS` entry is read for its IP only of the bounded texts (`peers.rs`).
        for (list, fields) in [
            ("CLIENTS", &["IP", "NAME", "LISTEN"][..]),
            ("SENDERS", &["IP"][..]),
        ] {
            all.push(E::NotAList(list));
            all.push(E::InvalidEntry { list, index: 0 });
            for field in fields {
                all.push(E::TooLong {
                    list,
                    index: 0,
                    field,
                });
            }
        }
        for list in ["CLIENTS", "SENDERS", "LISTEN"] {
            all.push(E::TooMany {
                list,
                limit: 1,
                received: 2,
            });
        }
        all
    }

    /// The variants a conforming server can cause are exactly those of the cases read through
    /// the service: CLIENTS, SENDERS and LISTEN over their bounds, a NAME and a listened
    /// address over their length. The body over its size is a client error, not a
    /// `PeersError`, and has its case too.
    #[test]
    fn a_conforming_server_can_produce_these_variants_and_no_other() {
        let can: Vec<String> = every_peers_error()
            .iter()
            .filter(|e| conforming_can_cause(e))
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(
            can,
            [
                r#"TooLong { list: "CLIENTS", index: 0, field: "NAME" }"#,
                r#"TooLong { list: "CLIENTS", index: 0, field: "LISTEN" }"#,
                r#"TooMany { list: "CLIENTS", limit: 1, received: 2 }"#,
                r#"TooMany { list: "SENDERS", limit: 1, received: 2 }"#,
                r#"TooMany { list: "LISTEN", limit: 1, received: 2 }"#,
            ]
        );
    }

    /// 2026-11-13, the map showed `peers not read: invalid PEERS reply: L...`. The client writes
    /// `invalid PEERS reply from <address>: <the variant>`, and the map drops the address: what
    /// followed was a variant whose text starts with `L`. Of every variant, one does: `LISTEN`
    /// over its bound. A deduction from the text shown, not a reproduction.
    #[test]
    fn the_prefix_seen_on_2026_11_13_names_one_variant() {
        let reply = |e: &oscq_core::PeersError| {
            crate::state::short_reason(&format!(
                "invalid PEERS reply from http://10.0.0.2:5000/?PEERS: {e}"
            ))
        };
        let starting_l: Vec<String> = every_peers_error()
            .iter()
            .filter(|e| reply(e).starts_with("invalid PEERS reply: L"))
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(
            starting_l,
            [r#"TooMany { list: "LISTEN", limit: 1, received: 2 }"#]
        );
    }

    /// The status bar's message as the frame shows it: its glyphs, an ellipsis included, and
    /// where.
    fn status_message(h: &Harness, out: &egui::FullOutput, starts: &str) -> (String, egui::Rect) {
        let bar = egui::PanelState::load(&h.ctx, egui::Id::new("status"))
            .unwrap()
            .outer_rect;
        let found: Vec<(String, egui::Rect)> = shown_texts(out)
            .into_iter()
            .filter(|(t, r, _)| bar.contains_rect(*r) && t.starts_with(starts))
            .map(|(t, r, _)| (t, r))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "one status message starting {starts:?}: {found:?}"
        );
        found[0].clone()
    }

    /// What the frame shows outside the status bar, each text's glyphs without their spaces:
    /// a tooltip wraps its text where it has room, and a space at a break is not drawn.
    fn shown_outside_status(h: &Harness, out: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        let bar = egui::PanelState::load(&h.ctx, egui::Id::new("status"))
            .unwrap()
            .outer_rect;
        shown_texts(out)
            .into_iter()
            .filter(|(_, r, _)| !bar.contains_rect(*r))
            .map(|(t, r, _)| (t.chars().filter(|c| !c.is_whitespace()).collect(), r))
            .collect()
    }

    /// The pointer left still on `rect` until its tooltip is shown: the frame that shows it.
    fn hover_still(h: &mut Harness, rect: egui::Rect) -> egui::FullOutput {
        let p = rect.center();
        h.frame_at(100.0, vec![egui::Event::PointerMoved(p)]);
        h.frame_at(100.1, Vec::new());
        h.frame_at(102.0, Vec::new());
        h.frame_at(102.1, Vec::new())
    }

    /// PRD 9.6 and CLAUDE.md law 1: a warning the status bar counts, hovering it names. A server
    /// whose `HOST_INFO` carries `"WS_IP":""`, as a REAPER server does, had that field dropped
    /// with nothing on screen saying which attribute it was or what it held, the count alone
    /// saying neither. The attribute, the value received and that it counts as absent are drawn
    /// on hover. Read as glyphs, not as the text a label was given, which stays whole when egui
    /// elides it (PITFALLS.md, `Galley::text()`).
    #[test]
    fn a_counted_warning_is_named_on_hover_with_its_attribute_and_its_value() {
        let mut h = harness();
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        let (info, diagnostics) =
            oscq_core::HostInfo::parse(br#"{"NAME":"Reaper","WS_IP":""}"#).unwrap();
        assert_eq!(
            diagnostics.len(),
            1,
            "the parser found the empty WS_IP: {diagnostics:?}"
        );
        let destination = info.osc_destination("127.0.0.1", 5678);
        h.events
            .send(Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            })
            .unwrap();
        h.events
            .send(Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(ONE_METHOD),
                report: parse_document(ONE_METHOD.as_bytes()).unwrap(),
            })
            .unwrap();
        h.frame_at(99.0, Vec::new());
        let out = h.frame_at(99.1, Vec::new());
        let (count, rect) = status_message(&h, &out, "1 node");
        // The exact line docs/acceptance.md tells the human to read, locked here.
        assert_eq!(
            count, "1 node, 1 warning",
            "the node and the warning, both counted in the singular"
        );
        let squeezed = |t: &str| -> String { t.chars().filter(|c| !c.is_whitespace()).collect() };
        let out = hover_still(&mut h, rect);
        let drawn: Vec<String> = shown_outside_status(&h, &out)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        let named = squeezed(r#"HOST_INFO WS_IP: "" treated as absent"#);
        assert!(
            drawn.contains(&named),
            "the attribute, its value and that it counts as absent, drawn on hover: {drawn:?}"
        );
    }

    /// The same `counted` inside the tooltip of the hidden nodes: one node hidden, not `1 nodes
    /// hidden`. Read as glyphs, whitespace dropped, as a wrapped tooltip draws no space at a
    /// break.
    #[test]
    fn one_hidden_node_is_one_node_in_the_tooltip() {
        const MIXED: &str = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]},"b":{"FULL_PATH":"/b","TYPE":"f","ACCESS":1,"VALUE":[0.5]}}}"#;
        let mut h = harness_with(Config {
            hide_read_only: true,
            ..Config::default()
        });
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        h.events
            .send(Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(MIXED),
                report: parse_document(MIXED.as_bytes()).unwrap(),
            })
            .unwrap();
        h.frame_at(99.0, Vec::new());
        let out = h.frame_at(99.1, Vec::new());
        let (count, rect) = status_message(&h, &out, "2 nodes");
        assert!(
            count.contains("1 hidden"),
            "one of the two is read only and hidden: {count:?}"
        );
        let out = hover_still(&mut h, rect);
        let drawn: Vec<String> = shown_outside_status(&h, &out)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert!(
            drawn.iter().any(|t| t.starts_with("1nodehidden")),
            "one node hidden, in the singular, on hover: {drawn:?}"
        );
    }

    /// PRD 9.1: the node count is written in words a reader does not stumble on, by the same
    /// `counted` as the warnings: one node, not `1 nodes`. Read as glyphs, not as the text a
    /// label was given (PITFALLS.md, `Galley::text()`).
    #[test]
    fn the_node_count_is_written_in_words_like_every_other_count() {
        const TWO_METHODS: &str = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","ACCESS":3,"VALUE":[0.5]},"b":{"FULL_PATH":"/b","TYPE":"f","ACCESS":3,"VALUE":[0.5]}}}"#;
        let mut h = harness();
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        let loaded = |doc: &str| Event::TreeLoaded {
            server_id: id,
            raw: Arc::from(doc),
            report: parse_document(doc.as_bytes()).unwrap(),
        };
        h.events.send(loaded(ONE_METHOD)).unwrap();
        h.frame_at(99.0, Vec::new());
        let out = h.frame_at(99.1, Vec::new());
        let (count, _) = status_message(&h, &out, "1 node");
        assert!(
            count.starts_with("1 node") && !count.starts_with("1 nodes"),
            "one node, in the singular: {count:?}"
        );

        h.events.send(loaded(TWO_METHODS)).unwrap();
        h.frame_at(100.0, Vec::new());
        let out = h.frame_at(100.1, Vec::new());
        let (count, _) = status_message(&h, &out, "2 node");
        assert!(
            count.starts_with("2 nodes"),
            "two nodes, in the plural: {count:?}"
        );
    }

    /// PRD 9.6: a warning of the `HOST_INFO` is read before any tree is asked for, so it stands
    /// without one. A server whose tree never loads is where it matters most, and it was the one
    /// place the count said nothing at all. The count is written in words a reader does not
    /// stumble on: one warning, not `1 warnings`. Read as glyphs, not as the text a label was
    /// given (PITFALLS.md, `Galley::text()`).
    #[test]
    fn a_host_info_warning_shows_with_no_tree_and_its_count_is_written_in_words() {
        let mut h = harness();
        let s = server();
        let id = s.id;
        h.events.send(Event::ServerFound(s)).unwrap();
        h.frame(Vec::new());
        h.app.act(&h.ctx.clone(), Action::SelectServer(id));
        let host_info = |json: &str| {
            let (info, diagnostics) = oscq_core::HostInfo::parse(json.as_bytes()).unwrap();
            let destination = info.osc_destination("127.0.0.1", 5678);
            Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            }
        };
        // No tree is ever loaded here: the HOST_INFO is all that has been read.
        h.events
            .send(host_info(r#"{"NAME":"Reaper","WS_IP":""}"#))
            .unwrap();
        h.frame_at(99.0, Vec::new());
        let out = h.frame_at(99.1, Vec::new());
        assert!(
            h.app.state.entry(id).unwrap().tree.is_none(),
            "no tree, so no node count to carry the warning"
        );
        let (count, rect) = status_message(&h, &out, "1 warning");
        assert_eq!(count, "1 warning", "one warning, in the singular");
        let squeezed = |t: &str| -> String { t.chars().filter(|c| !c.is_whitespace()).collect() };
        let out = hover_still(&mut h, rect);
        let drawn: Vec<String> = shown_outside_status(&h, &out)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert!(
            drawn.contains(&squeezed(r#"HOST_INFO WS_IP: "" treated as absent"#)),
            "named on hover with no tree at all: {drawn:?}"
        );

        // Two unusable attributes, counted in the plural.
        h.events
            .send(host_info(r#"{"NAME":"Reaper","WS_IP":"","OSC_IP":""}"#))
            .unwrap();
        h.frame_at(103.0, vec![egui::Event::PointerGone]);
        let out = h.frame_at(103.1, Vec::new());
        let (count, _) = status_message(&h, &out, "2 warning");
        assert_eq!(count, "2 warnings", "two warnings, in the plural");
    }

    /// PRD 9.6: a failed reading of peers is in the status line with its reason, which the map
    /// cuts to the width of a node. The line cuts it too, and its whole is on hover, drawn in
    /// the window. The selected server's on every tab; on the map, which shows every server,
    /// another server's too, named.
    #[test]
    fn the_whole_reason_of_a_failed_peers_reading_reaches_the_status_line() {
        let mut h = harness();
        let other = peer_server(&mut h, "Other", "10.0.0.2", 5000, true, ONE_METHOD);
        let selected = peer_server(&mut h, "Selected", "10.0.0.1", 5000, true, ONE_METHOD);
        let reason = format!(
            "invalid PEERS reply from http://10.0.0.1:5000/?PEERS: LISTEN holds {} entries, \
             more than the {} this client reads",
            oscq_core::peers::MAX_LISTEN + 1,
            oscq_core::peers::MAX_LISTEN
        );
        let refused = |id, reason: &str| Event::Peers {
            server_id: id,
            at: Instant::now(),
            result: Err(reason.to_owned()),
        };
        h.events.send(refused(selected, &reason)).unwrap();
        h.app.view.tab = Tab::Map;
        h.frame_at(99.0, Vec::new());
        let out = h.frame_at(99.1, Vec::new());
        let whole = format!("peers not read: {reason}");
        let (shown, rect) = status_message(&h, &out, "peers not read: ");
        assert!(
            shown.ends_with('\u{2026}') && shown.len() < whole.len(),
            "the line cuts it: {shown:?}"
        );
        let squeezed = |t: &str| -> String { t.chars().filter(|c| !c.is_whitespace()).collect() };
        let out = hover_still(&mut h, rect);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 700.0));
        let tips: Vec<(String, egui::Rect)> = shown_outside_status(&h, &out)
            .into_iter()
            .filter(|(t, _)| *t == squeezed(&whole))
            .collect();
        assert_eq!(tips.len(), 1, "the whole reason drawn on hover, once");
        assert!(
            screen.contains_rect(tips[0].1),
            "inside the window: {:?}",
            tips[0].1
        );

        // Another server's, on the map: named, after the selected one's, both whole on hover.
        let short = "http://10.0.0.2:5000/?PEERS answered HTTP 500";
        h.events.send(refused(other, short)).unwrap();
        h.frame_at(103.0, vec![egui::Event::PointerGone]);
        let out = h.frame_at(103.1, Vec::new());
        let (shown, rect) = status_message(&h, &out, "peers not read: ");
        assert!(shown.ends_with('\u{2026}'), "{shown:?}");
        let out = hover_still(&mut h, rect);
        let drawn: Vec<String> = shown_outside_status(&h, &out)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        for line in [whole.clone(), format!("peers of Other not read: {short}")] {
            assert!(
                drawn.contains(&squeezed(&line)),
                "{line:?} on hover: {drawn:?}"
            );
        }
        // Without a failure of its own, the selected server's line names the other one.
        h.events
            .send(peers_read(
                selected,
                Duration::ZERO,
                max_listening_to_a(),
                None,
            ))
            .unwrap();
        h.frame_at(104.0, vec![egui::Event::PointerGone]);
        let out = h.frame_at(104.1, Vec::new());
        let (_, rect) = status_message(&h, &out, "peers of Other");
        let out = hover_still(&mut h, rect);
        let line = squeezed(&format!("peers of Other not read: {short}"));
        assert_eq!(
            shown_outside_status(&h, &out)
                .iter()
                .filter(|(t, _)| *t == line)
                .count(),
            1,
            "whole on hover, once"
        );
        // On the tree, the map's other servers are not this server's business.
        h.app.view.tab = Tab::Tree;
        h.frame_at(105.0, vec![egui::Event::PointerGone]);
        let out = h.frame_at(105.1, Vec::new());
        assert!(
            !shown_texts(&out)
                .iter()
                .any(|(t, _, _)| t.contains("not read")),
            "nothing of Other on the tree"
        );
    }

    fn named_service_harness(config: Config) -> Harness {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (ev_tx, ev_rx) = flume::unbounded();
        let commands = network_service(rt.handle(), ev_tx, Arc::new(|| {}), &config);
        let ctx = egui::Context::default();
        let app = InspectorApp::with_backend(
            &ctx,
            Backend {
                commands,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            config,
            None,
        );
        Harness {
            ctx,
            app,
            commands: flume::unbounded().1,
            events: flume::unbounded().0,
            _rt: rt,
            size: egui::vec2(1100.0, 700.0),
        }
    }

    /// `max_tree_bytes` of the config reaches the reading of a server: a tree above it is refused
    /// and the window says the limit, one below it is read. Real service, synthetic server.
    #[test]
    fn the_largest_tree_the_config_sets_is_the_one_applied() {
        use crate::synthetic::{SyntheticServer, borrowed, large_routes};
        let srv = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let routes = large_routes(200, 9);
        let server = srv
            .block_on(SyntheticServer::start_ws("127.0.0.1:0", borrowed(&routes)))
            .unwrap();
        let key = format!("127.0.0.1:{}", server.addr.port());
        let launch = |max_tree_bytes: u64| {
            let mut h = named_service_harness(Config {
                manual_entries: vec![key.clone()],
                last_selected: Some(key.clone()),
                max_tree_bytes,
                ..Config::default()
            });
            h.app.startup(&h.ctx.clone(), "connect-all");
            h
        };
        let mut refused = launch(2000);
        wait_for(&mut refused, "an answer to the tree", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| e.tree.is_some() || e.last_error.is_some())
        });
        let e = refused.app.state.selected_entry().unwrap();
        assert!(e.tree.is_none(), "a tree above the limit was read");
        let said = &e.last_error.as_ref().unwrap().message;
        assert!(said.ends_with("is larger than 2000 bytes"), "{said}");

        let mut read = launch(0);
        wait_for(&mut read, "the tree, under the default limit", |a| {
            a.state.selected_entry().is_some_and(|e| e.tree.is_some())
        });
    }

    // ------------------------------------------------------------ failures in the log

    /// Set in the environment of the process the test of the log starts.
    const LOG_CHILD: &str = "OSCQ_INSPECTOR_LOG_CHILD";
    /// Between the fields of a line the child reports.
    const SEP: char = '\u{1f}';

    /// Every way a server that follows the extension (PRD 7.6) can make this client refuse its
    /// `?PEERS` reply, by name: the bounds are this client's (decision of 2026-11-13), the
    /// extension sets none, so a conforming server can pass each. See
    /// [`a_conforming_server_can_produce_these_variants_and_no_other`] for the variants it
    /// cannot produce.
    fn peers_failure_cases() -> Vec<(&'static str, crate::synthetic::Reply)> {
        use crate::synthetic::Reply;
        use oscq_core::peers::{MAX_CLIENTS, MAX_LISTEN, MAX_PEERS_BODY, MAX_SENDERS, MAX_TEXT};
        let json = |v: serde_json::Value| Reply::json(v.to_string());
        let paths = |n: usize| -> Vec<String> { (0..n).map(|i| format!("/p{i}")).collect() };
        let entry = |i: usize| serde_json::json!({"IP": "10.0.0.9", "PORT": 1 + i % 60000});
        let long_path = format!("/{}", "a".repeat(MAX_TEXT));
        // Valid JSON, valid entries, more bytes than the client reads.
        let over_body = {
            let n = MAX_PEERS_BODY / 8 + 1;
            json(serde_json::json!({"CLIENTS": [
                {"IP": "10.0.0.9", "PORT": 1, "LISTEN": paths(n)}
            ]}))
        };
        vec![
            (
                "CLIENTS over its bound",
                json(
                    serde_json::json!({ "CLIENTS": (0..=MAX_CLIENTS).map(entry).collect::<Vec<_>>() }),
                ),
            ),
            (
                "SENDERS over its bound",
                json(
                    serde_json::json!({ "SENDERS": (0..=MAX_SENDERS).map(entry).collect::<Vec<_>>() }),
                ),
            ),
            (
                "LISTEN over its bound",
                json(serde_json::json!({"CLIENTS": [
                    {"IP": "10.0.0.9", "PORT": 40001, "NAME": "Max", "LISTEN": paths(MAX_LISTEN + 1)}
                ]})),
            ),
            (
                "NAME over its length",
                json(serde_json::json!({"CLIENTS": [
                    {"IP": "10.0.0.9", "PORT": 40001, "NAME": "n".repeat(MAX_TEXT + 1)}
                ]})),
            ),
            (
                "a listened address over its length",
                json(serde_json::json!({"CLIENTS": [
                    {"IP": "10.0.0.9", "PORT": 40001, "LISTEN": [long_path]}
                ]})),
            ),
            ("the reply over its size", over_body),
        ]
    }

    /// One server that declares `PEERS` and answers `/?PEERS` with `reply`, read twice through
    /// the real service with the map shown: the reason the window holds, the server's address
    /// as the log names it, how many times `?PEERS` was asked, and how many times the reason
    /// is drawn whole on hover of the status bar's message.
    fn read_failing_peers(reply: crate::synthetic::Reply) -> (String, String, usize, usize) {
        use crate::synthetic::{Reply, SyntheticServer, borrowed, host_info_json, large_routes};
        let srv = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let mut routes = large_routes(20, 9);
        routes.push((
            "/?HOST_INFO".to_owned(),
            Reply::json(host_info_json("declares", 9, true)),
        ));
        routes.push(("/?PEERS".to_owned(), reply));
        let server = srv
            .block_on(SyntheticServer::start_ws("127.0.0.1:0", borrowed(&routes)))
            .unwrap();
        let key = format!("127.0.0.1:{}", server.addr.port());
        let mut h = named_service_harness(Config {
            manual_entries: vec![key.clone()],
            last_selected: Some(key.clone()),
            ..Config::default()
        });
        h.app.startup(&h.ctx.clone(), "map,connect-all");
        wait_for(&mut h, "the peers refused", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| e.peers.failure.is_some() && !e.peers.asked)
        });
        // Read again, refused again the same way.
        let asked = || {
            server
                .ws
                .requests()
                .iter()
                .filter(|r| *r == "/?PEERS")
                .count()
        };
        let id = h.app.state.selected.unwrap();
        h.app
            .act(&h.ctx.clone(), Action::ReadPeers(PeersScope::All));
        wait_for(&mut h, "a second reading, answered", |a| {
            asked() >= 2 && a.state.entry(id).is_some_and(|e| !e.peers.asked)
        });
        let reason = h
            .app
            .state
            .entry(id)
            .and_then(|e| e.peers.failure.clone())
            .unwrap();
        h.frame_at(99.0, Vec::new());
        let out = h.frame_at(99.1, Vec::new());
        let (_, rect) = status_message(&h, &out, "peers not read");
        let out = hover_still(&mut h, rect);
        let whole: String = format!("peers not read: {reason}")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let shown = shown_outside_status(&h, &out)
            .iter()
            .filter(|(t, _)| *t == whole)
            .count();
        (reason, format!("http://{key}/"), asked(), shown)
    }

    /// The process the test of the log starts: logging as the application does, it reads each
    /// case and reports what the window holds. Does nothing in any other process.
    #[test]
    #[ignore = "run by a_failed_peers_reading_is_logged_whole_without_rust_log, in its own process"]
    fn child_logs_failed_peers() {
        if std::env::var_os(LOG_CHILD).is_none() {
            return;
        }
        crate::init_logging();
        for (case, reply) in peers_failure_cases() {
            let (reason, server, asked, shown) = read_failing_peers(reply);
            // On a line of its own: the test harness writes the test's name before it.
            println!("\nCASE{SEP}{case}{SEP}{server}{SEP}{asked}{SEP}{shown}{SEP}{reason}");
        }
    }

    /// Text without its ANSI colour sequences.
    fn without_ansi(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Each case of [`peers_failure_cases`] read in a process of its own, started as the
    /// application is with no `RUST_LOG` in its environment: (case, server, times asked, reason
    /// held by the window, the lines of the log that name the server and give the reason whole,
    /// the times the status bar's hover draws it whole).
    fn logged_peers_failures() -> Vec<(String, String, usize, String, usize, usize)> {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::child_logs_failed_peers",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(LOG_CHILD, "1")
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        let text = without_ansi(&format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
        assert!(out.status.success(), "the child failed: {text}");
        let cases: Vec<(String, String, usize, String, usize, usize)> = text
            .lines()
            .filter_map(|l| l.split_once(&format!("CASE{SEP}")).map(|(_, r)| r))
            .map(|l| {
                let f: Vec<&str> = l.splitn(5, SEP).collect();
                let (server, reason) = (f[1], f[4]);
                let lines = text
                    .lines()
                    .filter(|l| {
                        l.contains(" WARN ")
                            && l.contains(&format!("server={server}"))
                            && l.contains(&format!("peers not read: {reason}"))
                    })
                    .count();
                (
                    f[0].to_owned(),
                    server.to_owned(),
                    f[2].parse().unwrap(),
                    reason.to_owned(),
                    lines,
                    f[3].parse().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            cases.len(),
            peers_failure_cases().len(),
            "every case reported: {text}"
        );
        cases
    }

    /// Without `RUST_LOG`, a server whose `?PEERS` fails produces a log line naming the server
    /// and giving the reason whole, the reason the window holds and cuts to fit. Met on
    /// 2026-11-13: the map showed `peers not read: invalid PEERS reply: L...` and the log, at
    /// `RUST_LOG=info`, had nothing. Read twice and refused the same way, it is logged once.
    /// In a process of its own: a log is a process's, and a test beside others shares it.
    #[test]
    fn a_failed_peers_reading_is_logged_whole_without_rust_log() {
        for (case, server, asked, reason, lines, _) in logged_peers_failures() {
            assert!(asked >= 2, "{case}: asked twice, {asked}");
            assert_eq!(
                lines, 1,
                "{case}: one line naming {server}, {reason:?} whole"
            );
            if case == "LISTEN over its bound" {
                assert_eq!(
                    reason,
                    format!(
                        "invalid PEERS reply from {server}?PEERS: LISTEN holds {} entries, more \
                         than the {} this client reads",
                        oscq_core::peers::MAX_LISTEN + 1,
                        oscq_core::peers::MAX_LISTEN
                    )
                );
            }
        }
    }

    /// M7, the whole path: the real network service against three synthetic servers, one that
    /// declares the extension and answers, one that declares it and then fails on `?PEERS`,
    /// one that declares nothing. The first is told this application's name, is drawn with
    /// this application and its other client, and its tree badges the method that client
    /// listens to and no other, this application's own listens left out. The second is drawn
    /// with its failure. The third is drawn as not publishing its peers, and is neither named
    /// to nor asked.
    #[test]
    fn three_synthetic_servers_are_read_drawn_and_badged_through_the_real_service() {
        use crate::synthetic::{
            PeersMode, Reply, SyntheticServer, borrowed, host_info_json, large_routes,
        };
        let srv = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let start = |name: &str, declares: bool, mode: PeersMode| {
            let mut routes = large_routes(300, 9);
            routes.push((
                "/?HOST_INFO".to_owned(),
                Reply::json(host_info_json(name, 9, declares)),
            ));
            let s = srv
                .block_on(SyntheticServer::start_ws("127.0.0.1:0", borrowed(&routes)))
                .unwrap();
            s.ws.set_peers(mode);
            s
        };
        let answers = start("answers", true, PeersMode::Serve);
        let fails = start("fails", true, PeersMode::Fail);
        // It would answer if asked: the test is that it is not.
        let silent = start("silent", false, PeersMode::Serve);
        answers.ws.set_other_peers(
            vec![serde_json::json!({
                "IP": "10.0.0.9", "PORT": 40001, "NAME": "Max", "LISTEN": ["/g0/p1"], "PACKETS": 4
            })],
            Vec::new(),
        );
        let key = |s: &SyntheticServer| format!("127.0.0.1:{}", s.addr.port());
        let mut h = named_service_harness(Config {
            manual_entries: vec![key(&answers), key(&fails), key(&silent)],
            last_selected: Some(key(&answers)),
            ..Config::default()
        });
        h.size = MAP_WINDOW;
        // As a launch of the real binary tests does.
        h.app.startup(&h.ctx.clone(), "map,connect-all");
        assert_eq!(h.app.view.tab, Tab::Map);
        let entry = |a: &InspectorApp, key: &str| {
            let i = a.state.servers.iter().position(|e| e.key() == key).unwrap();
            a.state.servers[i].server.id
        };
        let (keys, own_key) = ([key(&answers), key(&fails), key(&silent)], key(&answers));
        wait_for(
            &mut h,
            "the three connected, their peers read or refused",
            |a| {
                a.state
                    .servers
                    .iter()
                    .all(|e| e.conn == ConnState::Connected && e.tree.is_some())
                    && a.state
                        .entry(entry(a, &keys[0]))
                        .unwrap()
                        .peers
                        .snapshot
                        .is_some()
                    && a.state
                        .entry(entry(a, &keys[1]))
                        .unwrap()
                        .peers
                        .failure
                        .is_some()
                    && a.state.entry(entry(a, &keys[0])).unwrap().ws == WsState::Open
            },
        );
        // A reading made with the socket open: this application is among the clients.
        h.app
            .act(&h.ctx.clone(), Action::ReadPeers(PeersScope::All));
        wait_for(&mut h, "this application among the clients", |a| {
            a.state
                .entry(entry(a, &own_key))
                .and_then(|e| e.peers.snapshot.as_ref())
                .is_some_and(|s| s.this_client.is_some())
        });
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        centre_place(&h, &out, APP_NAME);
        centre_place(&h, &out, "this application");
        centre_place(&h, &out, "Max");
        centre_place(&h, &out, "2 clients, no UDP source");
        centre_place(&h, &out, "does not publish its peers");
        centre_place(&h, &out, "peers not read: answered HTTP 500");
        let edges = drawn_edges(&out);
        assert_eq!(
            edges.of(map::EDGE_CLIENT).len(),
            6,
            "two edges, this application's and Max's: {:?}",
            edges.segments
        );
        assert_eq!(edges.segments.len(), 6, "and no other");

        // What each server was told and asked.
        let commands = |s: &SyntheticServer| -> Vec<String> {
            s.ws.received()
                .iter()
                .map(|t| {
                    let v: serde_json::Value = serde_json::from_str(t).unwrap();
                    v["COMMAND"].as_str().unwrap().to_owned()
                })
                .collect()
        };
        let first: serde_json::Value = serde_json::from_str(&answers.ws.received()[0]).unwrap();
        assert_eq!(
            first,
            serde_json::json!({"COMMAND": "CLIENT_NAME", "DATA": "OSCQuery Inspector"}),
            "named first, under the application's name"
        );
        assert!(!commands(&silent).iter().any(|c| c == "CLIENT_NAME"));
        assert!(
            !silent.ws.requests().iter().any(|t| t.contains("PEERS")),
            "the silent server is not asked: {:?}",
            silent.ws.requests()
        );
        assert!(fails.ws.requests().iter().any(|t| t == "/?PEERS"));

        // The tree of the first: the method Max listens to is badged, and no other, though
        // this application listens to every one of them once they are on screen.
        h.app.view.tab = Tab::Tree;
        h.app.act(&h.ctx.clone(), Action::Toggle("/g0".into()));
        wait_for(&mut h, "/g0 on screen and listened to", |a| {
            a.state
                .selected_entry()
                .is_some_and(|e| e.listening.contains("/g0/p0") && e.listening.contains("/g0/p1"))
        });
        srv.block_on(answers.ws.wait("the listens", |w| {
            w.listens().contains("/g0/p0") && w.listens().contains("/g0/p1")
        }));
        // Refresh, as a user would, until a reading made after the listens holds them: a
        // reading still on its way is not asked again.
        let holds = |a: &InspectorApp| {
            a.state
                .selected_entry()
                .and_then(|e| e.peers.snapshot.as_ref())
                .is_some_and(|s| {
                    s.this_client.is_some_and(|i| {
                        s.peers.clients[i]
                            .listen
                            .as_ref()
                            .is_some_and(|l| l.iter().any(|p| p == "/g0/p0"))
                    })
                })
        };
        let end = Instant::now() + Duration::from_secs(10);
        while !holds(&h.app) {
            assert!(
                Instant::now() < end,
                "no reading holds this application's listens"
            );
            h.app
                .act(&h.ctx.clone(), Action::ReadPeers(PeersScope::Selected));
            h.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(20));
        }
        h.frame(Vec::new());
        let out = h.frame(Vec::new());
        assert_eq!(
            drawn_badges(&h, &out),
            [("p1".to_owned(), "1".to_owned())],
            "the one method a peer listens to, counted once: this application is not a peer"
        );
    }

    /// PRD 10, measured on the synthetic server's 5000 node document. Run on a release build:
    /// `cargo test --release -p oscq-inspector -- --ignored budget_ --nocapture --test-threads=1`.
    mod budgets {
        use super::*;
        use crate::synthetic::large_document;

        fn release_only() {
            if cfg!(debug_assertions) {
                panic!("budgets are measured on a release build: cargo test --release");
            }
        }

        /// Median, 95th percentile and maximum, printed with the budget.
        fn report(name: &str, budget: Duration, mut v: Vec<Duration>) -> Duration {
            v.sort();
            let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            let p95 = at(0.95);
            println!(
                "BUDGET {name}: n {} median {:.3} ms, p95 {:.3} ms, max {:.3} ms, budget {:.0} ms",
                v.len(),
                ms(at(0.5)),
                ms(p95),
                ms(at(1.0)),
                ms(budget)
            );
            p95
        }

        fn key_event(key: Key) -> egui::Event {
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }
        }

        /// Budget 2: parse the document, model it as the window does (state, path index, the
        /// rows of the collapsed tree), under 150 ms.
        #[test]
        #[ignore = "budget, release build"]
        fn budget_parse_and_model_5000_nodes() {
            release_only();
            let doc = large_document(5000);
            let mut times = Vec::new();
            for _ in 0..30 {
                let t0 = Instant::now();
                let report = parse_document(doc.as_bytes()).unwrap();
                let mut st = AppState::default();
                let s = server();
                let id = s.id;
                st.apply(Event::ServerFound(s));
                st.apply(Event::TreeLoaded {
                    server_id: id,
                    raw: Arc::from(doc.as_str()),
                    report,
                });
                let t = st.entry(id).unwrap().tree.as_ref().unwrap();
                let rows = tree::visible_rows(&t.root, &[], &t.expanded);
                times.push(t0.elapsed());
                assert_eq!((t.paths.len(), rows.len()), (5051, 50));
            }
            let budget = Duration::from_millis(150);
            assert!(report("parse and model 5000 nodes", budget, times) < budget);
        }

        /// Budget 3: frames while scrolling the fully expanded tree, 5050 rows, under 8 ms at
        /// p95. Measured on the CPU: the whole frame plus tessellation; GPU time is not included.
        #[test]
        #[ignore = "budget, release build"]
        fn budget_frame_time_scrolling_5000_nodes() {
            release_only();
            let mut h = harness();
            let id = connected(&mut h, &large_document(5000));
            h.frame(Vec::new());
            let t = h.app.state.entry_mut(id).unwrap().tree.as_mut().unwrap();
            t.expanded.extend((0..50).map(|g| format!("/g{g}")));
            h.app.view.expanded_gen += 1;
            h.ctx
                .all_styles_mut(|s| s.scroll_animation = egui::style::ScrollAnimation::none());
            h.frame(Vec::new());
            let first = h.app.view.visible_methods.first().cloned();
            let mut times = Vec::new();
            for _ in 0..400 {
                let events = vec![
                    egui::Event::PointerMoved(egui::pos2(700.0, 350.0)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -45.0),
                        phase: egui::TouchPhase::Move,
                        modifiers: Modifiers::NONE,
                    },
                ];
                let t0 = Instant::now();
                let out = h.frame(events);
                let _ = h.ctx.tessellate(out.shapes, out.pixels_per_point);
                times.push(t0.elapsed());
                h.sent();
            }
            assert_ne!(
                h.app.view.visible_methods.first().cloned(),
                first,
                "the tree scrolled"
            );
            let budget = Duration::from_millis(8);
            assert!(report("frame while scrolling 5050 rows", budget, times) < budget);
        }

        /// Map budget: frames of the map tab, eight servers and 24 peers, under 8 ms at p95,
        /// the pointer moving over the map and the map read again on every frame. Measured on
        /// the CPU, headless: the whole frame plus tessellation, GPU time not included. The
        /// real binary test measures the same with its rendering.
        #[test]
        #[ignore = "budget, release build"]
        fn budget_frame_time_map_8_servers_24_peers() {
            release_only();
            let mut h = harness();
            let doc = large_document(200);
            let ids: Vec<ServerId> = (0..8)
                .map(|i| {
                    peer_server(
                        &mut h,
                        &format!("map {i}"),
                        &format!("10.0.0.{}", i + 1),
                        5000,
                        true,
                        &doc,
                    )
                })
                .collect();
            let reading = |i: usize| {
                let clients: Vec<serde_json::Value> = (0..3)
                    .map(|c| {
                        serde_json::json!({
                            "IP": format!("10.1.{i}.{}", c + 1), "PORT": 40000 + c,
                            "NAME": format!("peer {i}.{c}"),
                            "LISTEN": [format!("/g0/p{c}"), format!("/g1/p{c}")],
                            "PACKETS": 10 * c
                        })
                    })
                    .collect();
                serde_json::json!({ "CLIENTS": clients })
            };
            h.app.view.tab = Tab::Map;
            h.frame(Vec::new());
            let mut times = Vec::new();
            for f in 0..400 {
                // A new reading of every server on each frame: the model is built again.
                for (i, id) in ids.iter().enumerate() {
                    h.events
                        .send(peers_read(*id, Duration::ZERO, reading(i), None))
                        .unwrap();
                }
                let x = 300.0 + (f % 100) as f32 * 5.0;
                let t0 = Instant::now();
                let out = h.frame(vec![egui::Event::PointerMoved(egui::pos2(x, 350.0))]);
                let _ = h.ctx.tessellate(out.shapes, out.pixels_per_point);
                times.push(t0.elapsed());
                h.sent();
            }
            let model = map::build(
                &h.app.state,
                Instant::now(),
                h.app.config.peers_poll(),
                APP_NAME,
            );
            assert_eq!(
                (model.nodes.len(), model.edges.len()),
                (8 + 24, 24),
                "eight servers and 24 peers drawn"
            );
            let budget = Duration::from_millis(8);
            assert!(report("frame on the map, 8 servers and 24 peers", budget, times) < budget);
        }

        /// Budget 5: connected, WebSocket live, 50 pinned listens: an idle frame asks for no
        /// repaint and sends nothing.
        #[test]
        #[ignore = "budget, release build"]
        fn budget_idle_repaints_with_50_listens() {
            release_only();
            let mut config = Config::default();
            config.pinned_paths.insert(
                "127.0.0.1:2345".into(),
                (0..50).map(|i| format!("/g0/p{i}")).collect(),
            );
            let mut h = harness_with(config);
            let id = connected(&mut h, &large_document(5000));
            h.events
                .send(Event::TransportState {
                    server_id: id,
                    state: oscq_core::TransportState::WebSocketLive,
                })
                .unwrap();
            // A tree appearing starts egui's scroll bar fade in, a few frames long: let it end.
            let mut settling = 0;
            while idle_delay(&h.frame(Vec::new())) != Duration::MAX {
                settling += 1;
                assert!(settling < 60, "still animating after 60 frames");
            }
            println!("BUDGET settle: {settling} animation frames after the tree appeared");
            assert_eq!(h.app.state.entry(id).unwrap().listening.len(), 50);
            h.sent();
            let mut repaints = 0;
            for _ in 0..100 {
                let out = h.frame(Vec::new());
                repaints += usize::from(idle_delay(&out) != Duration::MAX);
            }
            println!("BUDGET idle repaints: {repaints} of 100 idle frames asked for one, budget 0");
            assert_eq!(repaints, 0);
            assert!(h.sent().is_empty());
        }

        /// Budget 6: a slider moved with the keyboard, from the frame that reads the key to the
        /// UDP packet arriving on loopback, through the real network service, under 2 ms at p95.
        /// Loopback delivery is included, so this is an upper bound of the packet leaving.
        #[test]
        #[ignore = "budget, release build"]
        fn budget_slider_to_udp_packet() {
            release_only();
            let (mut h, _server, target) = live_harness(
                |key| Config {
                    manual_entries: vec![key.to_owned()],
                    last_selected: Some(key.to_owned()),
                    ..Config::default()
                },
                Vec::new(),
            );
            h.app.act(&h.ctx.clone(), Action::Toggle("/g0".into()));
            wait_for(&mut h, "/g0 loaded", |a| {
                a.state
                    .selected_entry()
                    .and_then(|e| e.tree.as_ref())
                    .is_some_and(|t| t.fetched.contains("/g0"))
            });
            h.app.view.selected_path = Some("/g0/p0".into());
            h.frame(Vec::new());
            h.key(Key::Enter);
            let mut times = Vec::new();
            for i in 0..300 {
                let k = if i % 2 == 0 {
                    Key::ArrowRight
                } else {
                    Key::ArrowLeft
                };
                let t0 = Instant::now();
                h.frame(vec![key_event(k)]);
                let packet = h._rt.block_on(target.recv());
                times.push(t0.elapsed());
                let rosc::OscPacket::Message(m) = packet else {
                    panic!("not a message")
                };
                assert_eq!(m.addr, "/g0/p0");
                h.frame(Vec::new());
            }
            let budget = Duration::from_millis(2);
            assert!(report("slider to UDP packet", budget, times) < budget);
        }
    }

    fn selected_raw(
        t: &crate::state::TreeState,
        selected: Option<&str>,
    ) -> (String, Option<String>) {
        json_source(t, selected).read()
    }

    #[test]
    fn json_selection_is_the_exact_received_subtree() {
        let raw =
            r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","VALUE":[1.0],"TYPE":"f"}}}"#;
        let t = crate::state::TreeState {
            root: parse_document(raw.as_bytes()).unwrap().root,
            raw: Arc::from(raw),
            ..Default::default()
        };
        assert_eq!(selected_raw(&t, None).0, raw);
        assert_eq!(
            selected_raw(&t, Some("/a")).0,
            r#"{"FULL_PATH":"/a","VALUE":[1.0],"TYPE":"f"}"#
        );
    }

    /// Runs frames until the window shows a text `shown` accepts, and gives the longest frame.
    fn longest_frame_until(h: &mut Harness, shown: impl Fn(&str) -> bool) -> Duration {
        let end = Instant::now() + Duration::from_secs(60);
        let mut longest = Duration::ZERO;
        loop {
            let t = Instant::now();
            let out = h.frame(Vec::new());
            longest = longest.max(t.elapsed());
            if shown_texts(&out).iter().any(|(t, _, _)| shown(t.trim())) {
                return longest;
            }
            assert!(Instant::now() < end, "the text never came");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// CLAUDE.md law 6: the JSON tab opened on a large document does not hold the window while
    /// the text is laid out, nor when that text is let go for another. The bound is a part of
    /// what the layout takes here and now, so that it holds on a slow machine as on a fast one.
    #[test]
    fn the_json_tab_does_not_hold_the_window_on_a_large_document() {
        let doc = crate::synthetic::large_document(200_000);
        let mut h = harness();
        connected(&mut h, &doc);
        h.frame(Vec::new());
        h.frame(Vec::new());
        let t = Instant::now();
        let lines = json_view::pretty(&doc);
        let layout = t.elapsed();
        drop(lines);
        let bound = layout / 5;

        h.app.view.tab = Tab::Json;
        let opened = longest_frame_until(&mut h, |t| t == r#""FULL_PATH": "/","#);
        println!("layout {layout:?}, longest frame while it opens {opened:?}");
        assert!(
            opened < bound,
            "a frame of {opened:?} to open a text laid out in {layout:?}"
        );

        h.app.view.selected_path = Some("/g0/p0".into());
        let left = longest_frame_until(&mut h, |t| t == r#""FULL_PATH": "/g0/p0","#);
        println!("longest frame while another text replaces it {left:?}");
        assert!(
            left < bound,
            "a frame of {left:?} to leave a text laid out in {layout:?}"
        );
    }

    /// While a text is laid out the JSON tab says so and shows none of another node, under a
    /// name that is not its own; a newer body of the same node leaves the text there until its
    /// own is ready, and the line above says so. The runtime's one thread is held by the test.
    #[test]
    fn the_json_tab_says_that_a_text_is_being_laid_out() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let hold = || {
            let (go, gate) = flume::bounded::<()>(1);
            rt.handle().spawn_blocking(move || gate.recv());
            go
        };
        let body = |b: u8| {
            format!(
                r#"{{"FULL_PATH":"/","CONTENTS":{{"a":{{"FULL_PATH":"/a","TYPE":"i","VALUE":[1]}},"b":{{"FULL_PATH":"/b","TYPE":"i","VALUE":[{b}]}}}}}}"#
            )
        };
        let load = |h: &mut Harness, id, raw: &str| {
            h.events
                .send(Event::TreeLoaded {
                    server_id: id,
                    raw: Arc::from(raw),
                    report: parse_document(raw.as_bytes()).unwrap(),
                })
                .unwrap();
        };
        // The texts of the centre: the header, and the lines of the document.
        let texts = |h: &mut Harness| -> Vec<String> {
            let out = h.frame(Vec::new());
            let shown = centre_texts(h, &out);
            shown
                .into_iter()
                .map(|(t, _)| t.trim().to_owned())
                .collect()
        };
        let has = |texts: &[String], t: &str| texts.iter().any(|x| x == t);
        let (a, b) = (r#""FULL_PATH": "/a","#, r#""FULL_PATH": "/b","#);
        let mut h = harness();
        h.app.backend.io = rt.handle().clone();
        let id = connected(&mut h, &body(2));
        h.app.view.tab = Tab::Json;
        h.app.view.selected_path = Some("/a".into());
        longest_frame_until(&mut h, |t| t == a);

        let go = hold();
        h.app.view.selected_path = Some("/b".into());
        for _ in 0..3 {
            let t = texts(&mut h);
            assert!(has(&t, "Laying out the text"), "{t:?}");
            assert!(!has(&t, a) && !has(&t, b), "{t:?}");
        }
        go.send(()).unwrap();
        longest_frame_until(&mut h, |t| t == b);
        assert!(has(&texts(&mut h), "2"), "the value of the first body");

        let go = hold();
        load(&mut h, id, &body(3));
        h.frame(Vec::new());
        let t = texts(&mut h);
        assert!(
            has(
                &t,
                "Subtree at /b, as received, a newer text being laid out"
            ),
            "{t:?}"
        );
        assert!(has(&t, "2") && !has(&t, "3"), "{t:?}");
        go.send(()).unwrap();
        longest_frame_until(&mut h, |t| t == "3");
        let t = texts(&mut h);
        assert!(
            has(&t, "Subtree at /b, as received") && !has(&t, "2"),
            "{t:?}"
        );
        // At rest again, nothing asks for a frame.
        assert!(h.app.view.json.job.is_none());
    }

    /// A server's renames move what the window holds of a node: the selection, and the pin,
    /// kept in the config. The JSON tab shows a node renamed since its body arrived as it was
    /// received, found under the path it had then, and says so. Nothing is read for them.
    #[test]
    fn renames_move_the_selection_the_pin_and_the_body_shown() {
        use crate::state::tracks;
        let mut h = harness();
        let id = connected(&mut h, &tracks::doc(&[1, 2, 3]));
        h.frame(Vec::new());
        let key = h.app.state.entry(id).unwrap().key();
        h.app
            .config
            .pinned_paths
            .insert(key.clone(), vec!["/tracks/3/id".into()]);
        h.app.view.selected_path = Some("/tracks/2/id".into());
        // What the window asks for the selection and the pin, before any rename.
        h.frame(Vec::new());
        let _ = h.sent();
        let rename = |h: &mut Harness, old: &str, new: &str| {
            h.events
                .send(Event::PathRenamed {
                    server_id: id,
                    old: old.into(),
                    new: new.into(),
                })
                .unwrap();
        };
        let subtree = |h: &mut Harness, path: &str, raw: &str| {
            h.events
                .send(Event::SubtreeLoaded {
                    server_id: id,
                    path: path.into(),
                    raw: Arc::from(raw),
                    report: parse_document(raw.as_bytes()).unwrap(),
                })
                .unwrap();
        };
        let note = |received: &str, now: &str| Some(received_note(received, now));
        let id_body = |n: usize, id: usize| {
            format!(r#"{{"FULL_PATH":"/tracks/{n}/id","TYPE":"i","ACCESS":3,"VALUE":[{id}]}}"#)
        };

        // A track inserted at the second place, announced as the REAPER server of PRISM
        // announces it: the tracks after it renamed from the last, then the track added, which
        // the service reads alone.
        rename(&mut h, "/tracks/3", "/tracks/4");
        rename(&mut h, "/tracks/2", "/tracks/3");
        h.events
            .send(Event::PathAdded {
                server_id: id,
                path: "/tracks/2".into(),
            })
            .unwrap();
        let added = tracks::track(2, 9);
        subtree(&mut h, "/tracks/2", &added);
        h.frame(Vec::new());
        assert_eq!(h.app.view.selected_path.as_deref(), Some("/tracks/3/id"));
        assert_eq!(h.app.config.pinned_paths[&key], ["/tracks/4/id"]);
        let reads: Vec<Command> = h
            .sent()
            .into_iter()
            .filter(|c| matches!(c, Command::RefreshTree { .. }))
            .collect();
        assert!(reads.is_empty(), "nothing read: {reads:?}");
        let t = h.app.state.entry(id).unwrap().tree.as_ref().unwrap();
        let full = parse_document(tracks::doc(&[1, 9, 2, 3]).as_bytes()).unwrap();
        assert_eq!(t.root, full.root, "the tree a full read gives");
        assert_eq!(
            selected_raw(t, Some("/tracks/3/id")),
            (id_body(2, 2), note("/tracks/2/id", "/tracks/3/id"))
        );
        assert_eq!(selected_raw(t, Some("/tracks/2")), (added, None));
        assert_eq!(selected_raw(t, Some("/tracks/1/id")), (id_body(1, 1), None));

        // A body of /tracks read after those, then renames: a track moved within it is found
        // in it under its former name; one it did not hold, brought in since, in the root
        // document, under the path it had there.
        rename(&mut h, "/tracks/4", "/aside");
        subtree(&mut h, "/tracks", &tracks::body(&[1, 9, 2]));
        rename(&mut h, "/tracks/1", "/tracks/5");
        rename(&mut h, "/aside", "/tracks/6");
        h.frame(Vec::new());
        let t = h.app.state.entry(id).unwrap().tree.as_ref().unwrap();
        assert_eq!(
            selected_raw(t, Some("/tracks/5/id")),
            (id_body(1, 1), note("/tracks/1/id", "/tracks/5/id"))
        );
        assert_eq!(
            selected_raw(t, Some("/tracks/6/id")),
            (id_body(3, 3), note("/tracks/3/id", "/tracks/6/id"))
        );
        assert_eq!(selected_raw(t, Some("/tracks/3/id")), (id_body(3, 2), None));
        assert_eq!(h.app.config.pinned_paths[&key], ["/tracks/6/id"]);
    }

    /// A document of `n` tracks, each with a trigger `/tracks/<n>/fire`.
    fn triggers(n: usize) -> String {
        let tracks: Vec<String> = (1..=n)
            .map(|i| {
                format!(
                    r#""{i}":{{"FULL_PATH":"/tracks/{i}","CONTENTS":{{"fire":{{"FULL_PATH":"/tracks/{i}/fire","TYPE":"I","ACCESS":2}}}}}}"#
                )
            })
            .collect();
        format!(
            r#"{{"FULL_PATH":"/","CONTENTS":{{"tracks":{{"FULL_PATH":"/tracks","CONTENTS":{{{}}}}}}}}}"#,
            tracks.join(",")
        )
    }

    /// The renames LiveOSCQuery 0.1.0 sends for a track moved from `from` to `to`, in its order
    /// (`restructure` of `app/server.py`): the tracks that go up from the last, then those that
    /// go down from the first, with no name in between. Each names a node by its place before
    /// the move, so that one goes to a name another still holds.
    fn moved_track(from: usize, to: usize) -> Vec<(usize, usize)> {
        let mut all = vec![(from, to)];
        if from < to {
            all.extend((from + 1..=to).map(|i| (i, i - 1)));
        } else {
            all.extend((to..from).map(|i| (i, i + 1)));
        }
        let (mut up, mut down): (Vec<_>, Vec<_>) = all.into_iter().partition(|(o, n)| n > o);
        up.sort_by_key(|(o, _)| std::cmp::Reverse(*o));
        down.sort_by_key(|(o, _)| *o);
        up.extend(down);
        up
    }

    /// A pinned row follows a track moved among the others, and what is clicked in it is sent to
    /// the track's new address. Seen on LiveOSCQuery 0.1.0 on 2026-12-21: the row of a track
    /// moved from 1 to 2 went on writing to `/live/tracks/1/mute`. The burst is taken in one
    /// frame, then one command a frame, as a long one is.
    #[test]
    fn a_pinned_row_writes_to_the_track_moved_and_not_to_its_old_address() {
        for (from, to) in [(1, 2), (2, 1), (1, 4), (4, 1), (2, 3)] {
            for frame_each in [false, true] {
                let what = format!("track {from} to {to}, a frame each: {frame_each}");
                let mut h = harness();
                let doc = triggers(4);
                let id = controllable(&mut h, "127.0.0.1", 2345, "S", &doc);
                let key = h.app.state.entry(id).unwrap().key();
                h.app
                    .config
                    .pinned_paths
                    .insert(key.clone(), vec![format!("/tracks/{from}/fire")]);
                h.app.view.selected_path = Some(format!("/tracks/{from}/fire"));
                h.frame(Vec::new());
                h.sent();
                for (old, new) in moved_track(from, to) {
                    h.events
                        .send(Event::PathRenamed {
                            server_id: id,
                            old: format!("/tracks/{old}"),
                            new: format!("/tracks/{new}"),
                        })
                        .unwrap();
                    if frame_each {
                        h.frame(Vec::new());
                    }
                }
                h.frame(Vec::new());
                let moved = format!("/tracks/{to}/fire");
                assert_eq!(h.app.config.pinned_paths[&key], [moved.as_str()], "{what}");
                assert_eq!(
                    h.app.view.selected_path.as_ref(),
                    Some(&moved),
                    "{what}: the selection"
                );
                // The PATH_CHANGED that ends the burst has the tracks read again.
                h.events
                    .send(Event::TreeLoaded {
                        server_id: id,
                        raw: Arc::from(doc.as_str()),
                        report: parse_document(doc.as_bytes()).unwrap(),
                    })
                    .unwrap();
                h.frame(Vec::new());
                let out = h.frame(Vec::new());
                h.sent();
                click(&mut h, place(&out, "send"), egui::PointerButton::Primary);
                let written: Vec<String> = h
                    .sent()
                    .into_iter()
                    .filter_map(|c| match c {
                        Command::SendOsc { path, .. } => Some(path.as_str().to_owned()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(written, [moved.as_str()], "{what}: written");
                assert!(
                    h.app.state.entry(id).unwrap().listening.contains(&moved),
                    "{what}: listened to at its new address"
                );
            }
        }
    }

    /// A text field shows the value the server gives, each new one, as the other widgets do. What
    /// is being typed is left alone meanwhile, sent with Enter, and followed again afterwards.
    /// Seen on LiveOSCQuery on 2026-12-25: a track inserted, Live renamed the next one
    /// `4-Wavetable` and its pinned row went on showing `3-Wavetable`.
    #[test]
    fn a_text_field_follows_the_value_of_its_server() {
        let mut h = harness();
        let doc = r#"{"FULL_PATH":"/","CONTENTS":{
            "name":{"FULL_PATH":"/name","TYPE":"s","ACCESS":3,"VALUE":["3-Wavetable"]}}}"#;
        let id = controllable(&mut h, "127.0.0.1", 2345, "Live", doc);
        let key = h.app.state.entry(id).unwrap().key();
        h.app.config.pinned_paths.insert(key, vec!["/name".into()]);
        let value = |h: &mut Harness, v: &str| {
            h.events
                .send(Event::ValueChanged {
                    server_id: id,
                    path: "/name".into(),
                    value: AttributeReply::Value(serde_json::json!([v])),
                })
                .unwrap();
            h.frame(Vec::new());
        };
        let fields = |h: &mut Harness, text: &str| -> Vec<egui::Rect> {
            let out = h.frame(Vec::new());
            drawn_text_rects(&out)
                .into_iter()
                .filter(|(t, _, _)| t == text)
                .map(|(_, r, _)| r)
                .collect()
        };
        h.frame(Vec::new());
        assert_eq!(
            fields(&mut h, "3-Wavetable").len(),
            2,
            "the tree's and the pin's"
        );

        value(&mut h, "4-Wavetable");
        let at = fields(&mut h, "4-Wavetable");
        assert_eq!(at.len(), 2, "both follow the server");

        // Typed into, the text stands while the server changes the value under it.
        click(&mut h, at[0], egui::PointerButton::Primary);
        h.key(Key::End);
        h.frame(vec![egui::Event::Text(" b".into())]);
        assert_eq!(fields(&mut h, "4-Wavetable b").len(), 2, "typed");
        value(&mut h, "5-Wavetable");
        assert_eq!(
            fields(&mut h, "4-Wavetable b").len(),
            2,
            "not taken from under it"
        );
        h.sent();
        h.key(Key::Enter);
        let sent: Vec<Vec<OscType>> = h
            .sent()
            .into_iter()
            .filter_map(|c| match c {
                Command::SendOsc { args, .. } => Some(args),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [vec![OscType::String("4-Wavetable b".into())]]);

        // What the server made of it is what shows.
        value(&mut h, "6-Wavetable");
        assert_eq!(fields(&mut h, "6-Wavetable").len(), 2, "followed again");
    }

    /// Every track pinned, each pin goes with its own track, and none is lost or doubled.
    #[test]
    fn every_pin_goes_with_its_own_track_when_one_is_moved() {
        for (from, to) in [(1, 2), (1, 4), (4, 1), (3, 2)] {
            let mut h = harness();
            let id = controllable(&mut h, "127.0.0.1", 2345, "S", &triggers(4));
            let key = h.app.state.entry(id).unwrap().key();
            // Each pin told apart by a name of its own below its track.
            let pins: Vec<String> = (1..=4).map(|i| format!("/tracks/{i}/was{i}")).collect();
            h.app.config.pinned_paths.insert(key.clone(), pins);
            let renames = moved_track(from, to);
            for (old, new) in &renames {
                h.events
                    .send(Event::PathRenamed {
                        server_id: id,
                        old: format!("/tracks/{old}"),
                        new: format!("/tracks/{new}"),
                    })
                    .unwrap();
            }
            h.frame(Vec::new());
            let expected: Vec<String> = (1..=4)
                .map(|i| {
                    let now = renames.iter().find(|(o, _)| *o == i).map_or(i, |(_, n)| *n);
                    format!("/tracks/{now}/was{i}")
                })
                .collect();
            assert_eq!(
                h.app.config.pinned_paths[&key], expected,
                "track {from} to {to}"
            );
        }
    }

    /// A server that renames through a free name, or renames one node twice, says each rename of
    /// the node where it then is: the pin follows step by step. A name taken in an earlier burst,
    /// ended by another structure command, is not the one a later rename speaks of.
    #[test]
    fn a_pin_follows_renames_that_name_a_node_where_it_is() {
        let mut h = harness();
        let id = controllable(&mut h, "127.0.0.1", 2345, "S", &triggers(3));
        let key = h.app.state.entry(id).unwrap().key();
        h.app
            .config
            .pinned_paths
            .insert(key.clone(), vec!["/tracks/1/fire".into()]);
        let rename = |h: &mut Harness, old: &str, new: &str| {
            h.events
                .send(Event::PathRenamed {
                    server_id: id,
                    old: old.into(),
                    new: new.into(),
                })
                .unwrap();
        };
        rename(&mut h, "/tracks/1", "/tracks/moving-0");
        rename(&mut h, "/tracks/2", "/tracks/1");
        rename(&mut h, "/tracks/moving-0", "/tracks/2");
        h.frame(Vec::new());
        assert_eq!(h.app.config.pinned_paths[&key], ["/tracks/2/fire"]);
        // Onto a name still held, and the burst ends there: the node that held it is gone.
        rename(&mut h, "/tracks/2", "/tracks/3");
        h.events
            .send(Event::PathRemoved {
                server_id: id,
                path: "/elsewhere".into(),
            })
            .unwrap();
        rename(&mut h, "/tracks/3", "/tracks/7");
        h.frame(Vec::new());
        assert_eq!(h.app.config.pinned_paths[&key], ["/tracks/7/fire"]);
    }

    #[test]
    fn manual_entries_from_config_are_listed() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (cmd_tx, _cmd_rx) = flume::unbounded();
        let (_ev_tx, ev_rx) = flume::unbounded();
        let config = Config {
            manual_entries: vec!["10.0.0.2:2345".into(), "bad".into()],
            ..Config::default()
        };
        let app = InspectorApp::with_backend(
            &egui::Context::default(),
            Backend {
                commands: cmd_tx,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            config,
            None,
        );
        assert_eq!(app.state.servers.len(), 1);
        assert_eq!(app.state.servers[0].server.origin, Origin::Manual);
        assert_eq!(app.history.len(), 1);
        assert_eq!(app.state.selected, None);
    }

    #[test]
    fn last_selected_manual_entry_is_restored_and_connected() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (cmd_tx, cmd_rx) = flume::unbounded();
        let (_ev_tx, ev_rx) = flume::unbounded();
        let config = Config {
            manual_entries: vec!["10.0.0.2:2345".into()],
            last_selected: Some("10.0.0.2:2345".into()),
            ..Config::default()
        };
        let app = InspectorApp::with_backend(
            &egui::Context::default(),
            Backend {
                commands: cmd_tx,
                events: ev_rx,
                io: rt.handle().clone(),
            },
            config,
            None,
        );
        assert!(app.state.selected.is_some());
        let sent: Vec<Command> = cmd_rx.try_iter().collect();
        assert!(matches!(
            sent.as_slice(),
            [Command::Connect { http_base, .. }] if http_base.as_str() == "http://10.0.0.2:2345/"
        ));
    }
}
