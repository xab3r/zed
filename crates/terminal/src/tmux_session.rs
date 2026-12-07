//! The gateway and the session model for tmux control mode.
//!
//! The gateway runs on a background thread. While control mode is active it is
//! the only writer to the PTY, because tmux reads each input line as a command.
//! It also feeds pane output to the pane emulators, so the foreground thread
//! does no VT parsing for tmux panes.

use std::{
    hash::{BuildHasher as _, Hasher as _, RandomState},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use collections::{HashMap, VecDeque};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    future::Fuse,
};
use gpui::{
    AppContext as _, BackgroundExecutor, Bounds, Context, Entity, EventEmitter, Subscription, Task,
    px,
};
use theme::ActiveTheme as _;
use util::paths::PathStyle;

use crate::{
    DEFAULT_SCROLL_HISTORY_LINES, Event, MAX_SCROLL_HISTORY_LINES, PtyEvent, PtyResources,
    Terminal, TerminalBackendEvent, TerminalBounds, TerminalBuilder, TerminalType,
    alacritty::{
        AlacrittyTermLock, ControlModeLink, OutputParser, RegexSearches, apply_config,
        pty_term_config, resize,
    },
    mappings::colors::to_vte_rgb,
    terminal_settings::{AlternateScroll, CursorShape},
    tmux::{
        EndReason, LIST_WINDOWS_COMMAND, MINIMUM_VERSION, Notification, PANE_INFO_SUBSCRIPTION,
        PAUSE_AFTER_SECONDS, PaneId, PaneSnapshot, SessionId, SnapshotPart, StreamEvent,
        TitleSequenceFilter, TmuxCommand, TmuxVersion, WindowEntry, WindowId, WindowLayout,
        color_report_commands, pane_info_command, pane_info_subscription_command, parse_pane_info,
        sanitize_command_line, send_keys_commands, snapshot_commands,
    },
};

/// An invalid flag makes every tmux command fail. tmux joins this line to text
/// that the user typed before control mode started, so that text cannot run.
const SYNC_COMMAND: &str = "--zed-sync";

/// The gateway wakes the panes once for this many stream events at most.
const MAX_EVENT_BATCH: usize = 512;

/// See [`ControlModeLink::stream_tx`].
const STREAM_QUEUE_SIZE: usize = 4096;

/// tmux writes whole lines. Text outside the protocol that gets no line end
/// in this time comes from a different program, usually the shell after the
/// tmux client is gone.
const PARTIAL_TEXT_TIMEOUT: Duration = Duration::from_secs(1);

/// The largest window size of tmux. Sizes come from the stream, and an
/// emulator of a much larger size would use all memory.
const MAX_PANE_CELLS: u32 = 10_000;

const MAX_MESSAGE_LINES: usize = 12;

/// The tmux state of a terminal that has a PTY.
pub(crate) struct ControlMode {
    active: Arc<AtomicBool>,
    force_end: Arc<AtomicBool>,
    stream_rx: Option<async_channel::Receiver<StreamEvent>>,
    requests_tx: Option<UnboundedSender<GatewayRequest>>,
    session: Option<Entity<TmuxSession>>,
    _tasks: Vec<Task<()>>,
}

impl ControlMode {
    pub(crate) fn new() -> (Self, ControlModeLink) {
        let (stream_tx, stream_rx) = async_channel::bounded(STREAM_QUEUE_SIZE);
        let active = Arc::new(AtomicBool::new(false));
        let force_end = Arc::new(AtomicBool::new(false));
        let link = ControlModeLink {
            active: active.clone(),
            force_end: force_end.clone(),
            stream_tx,
        };
        (
            Self {
                active,
                force_end,
                stream_rx: Some(stream_rx),
                requests_tx: None,
                session: None,
                _tasks: Vec::new(),
            },
            link,
        )
    }

    /// True from the first byte after the start sequence, before the foreground thread knows.
    pub(crate) fn is_active(&self) -> bool {
        // The reader thread sees a forced end only with the next bytes from
        // the PTY and can set `active` again before that.
        self.active.load(Ordering::Acquire) && !self.force_end.load(Ordering::Acquire)
    }

    fn request(&self, request: GatewayRequest) {
        if let Some(requests_tx) = &self.requests_tx {
            // The gateway is gone when the PTY is closed.
            requests_tx.unbounded_send(request).ok();
        }
    }
}

/// The link from a pane terminal to its tmux session.
pub(crate) struct TmuxPaneLink {
    pane: PaneId,
    columns: u32,
    rows: u32,
    requests_tx: UnboundedSender<GatewayRequest>,
}

impl TmuxPaneLink {
    pub(crate) fn send_keys(&self, bytes: &[u8]) {
        self.requests_tx
            .unbounded_send(GatewayRequest::SendKeys {
                pane: self.pane,
                bytes: bytes.to_vec(),
            })
            .ok();
    }

    /// tmux decides the grid size of a pane. The view only gives the cell size.
    pub(crate) fn constrain(&self, bounds: TerminalBounds) -> TerminalBounds {
        grid_bounds(
            self.columns,
            self.rows,
            bounds.cell_width,
            bounds.line_height,
            bounds.bounds.origin,
        )
    }
}

fn grid_bounds(
    columns: u32,
    rows: u32,
    cell_width: gpui::Pixels,
    line_height: gpui::Pixels,
    origin: gpui::Point<gpui::Pixels>,
) -> TerminalBounds {
    // Half a cell more than the grid, so that the division in
    // `TerminalBounds` cannot lose a column or a row to rounding.
    let size = gpui::size(
        cell_width * (columns.clamp(1, MAX_PANE_CELLS) as f32 + 0.5),
        line_height * (rows.clamp(1, MAX_PANE_CELLS) as f32 + 0.5),
    );
    TerminalBounds::new(line_height, cell_width, Bounds { origin, size })
}

#[derive(Clone)]
struct PaneTerminalConfig {
    cursor_shape: CursorShape,
    alternate_scroll: AlternateScroll,
    max_scroll_history_lines: Option<usize>,
    path_hyperlink_regexes: Vec<String>,
    path_hyperlink_timeout: Duration,
    window_id: u64,
    is_remote_terminal: bool,
    background_executor: BackgroundExecutor,
    path_style: PathStyle,
    /// The cell size of the gateway terminal. A pane has it until its own
    /// first paint, so that the first client size for tmux is already right.
    cell_width: gpui::Pixels,
    line_height: gpui::Pixels,
}

impl PaneTerminalConfig {
    fn history_limit(&self) -> usize {
        self.max_scroll_history_lines
            .unwrap_or(DEFAULT_SCROLL_HISTORY_LINES)
            .min(MAX_SCROLL_HISTORY_LINES)
    }
}

impl TerminalBuilder {
    fn new_tmux_pane(
        pane: PaneId,
        columns: u32,
        rows: u32,
        config: &PaneTerminalConfig,
        requests_tx: UnboundedSender<GatewayRequest>,
    ) -> TerminalBuilder {
        let bounds = grid_bounds(
            columns,
            rows,
            config.cell_width,
            config.line_height,
            gpui::Point::default(),
        );
        let mut builder = Self::new_display_only_with_bounds(
            config.cursor_shape,
            config.alternate_scroll,
            config.max_scroll_history_lines,
            config.window_id,
            &config.background_executor,
            config.path_style,
            bounds,
        );
        let terminal = &mut builder.terminal;
        // The display-only configuration turns OSC 52 off. A pane runs a real
        // program, so it gets the configuration of a PTY terminal.
        terminal.term_config = pty_term_config(config.history_limit(), config.cursor_shape);
        apply_config(&terminal.term, &terminal.term_config);
        terminal.hyperlink_regex_searches = RegexSearches::new(
            &config.path_hyperlink_regexes,
            config.path_hyperlink_timeout,
        );
        terminal.template.path_hyperlink_regexes = config.path_hyperlink_regexes.clone();
        terminal.template.path_hyperlink_timeout = config.path_hyperlink_timeout;
        terminal.is_remote_terminal = config.is_remote_terminal;
        terminal.tmux_pane = Some(TmuxPaneLink {
            pane,
            columns,
            rows,
            requests_tx,
        });
        builder
    }
}

impl Terminal {
    pub(crate) fn start_control_mode(&mut self, cx: &Context<Self>) {
        let TerminalType::Pty {
            resources: PtyResources::Active(pty_tx),
            ..
        } = &self.terminal_type
        else {
            return;
        };
        let Some(control_mode) = &mut self.control_mode else {
            return;
        };
        let Some(stream_rx) = control_mode.stream_rx.take() else {
            return;
        };

        let (requests_tx, requests_rx) = unbounded();
        let (updates_tx, mut updates_rx) = unbounded();
        let writer = pty_tx.clone();
        let gateway = Gateway::new(
            Box::new(move |bytes| writer.notify(bytes)),
            updates_tx,
            new_sync_marker(),
            control_mode.force_end.clone(),
        );
        let gateway_task = cx.background_spawn(run_gateway(
            gateway,
            stream_rx,
            requests_rx,
            cx.background_executor().clone(),
        ));
        let update_task = cx.spawn(async move |terminal, cx| {
            while let Some(update) = updates_rx.next().await {
                let result = terminal.update(cx, |terminal, cx| {
                    terminal.handle_tmux_update(update, cx);
                });
                if result.is_err() {
                    break;
                }
            }
        });
        control_mode.requests_tx = Some(requests_tx);
        control_mode._tasks = vec![gateway_task, update_task];
    }

    fn handle_tmux_update(&mut self, update: GatewayUpdate, cx: &mut Context<Self>) {
        let Some(control_mode) = &mut self.control_mode else {
            return;
        };
        match update {
            GatewayUpdate::Started => {
                let Some(requests_tx) = control_mode.requests_tx.clone() else {
                    return;
                };
                let config = PaneTerminalConfig {
                    cursor_shape: self.template.cursor_shape,
                    alternate_scroll: self.template.alternate_scroll,
                    max_scroll_history_lines: self.template.max_scroll_history_lines,
                    path_hyperlink_regexes: self.template.path_hyperlink_regexes.clone(),
                    path_hyperlink_timeout: self.template.path_hyperlink_timeout,
                    window_id: self.template.window_id,
                    is_remote_terminal: self.is_remote_terminal,
                    background_executor: self.background_executor.clone(),
                    path_style: self.path_style,
                    cell_width: self.last_content.terminal_bounds.cell_width,
                    line_height: self.last_content.terminal_bounds.line_height,
                };
                control_mode.session = Some(cx.new(|cx| TmuxSession::new(requests_tx, config, cx)));
                cx.emit(Event::TmuxSessionChanged);
                cx.notify();
            }
            GatewayUpdate::Ended => {
                if control_mode.session.take().is_some() {
                    cx.emit(Event::TmuxSessionChanged);
                    cx.notify();
                }
            }
            update => {
                if let Some(session) = &control_mode.session {
                    session.update(cx, |session, cx| session.handle_update(update, cx));
                }
            }
        }
    }

    /// The tmux session that this terminal shows, while a program in it runs tmux control mode.
    pub fn tmux_session(&self) -> Option<&Entity<TmuxSession>> {
        self.control_mode.as_ref()?.session.as_ref()
    }

    /// The tmux pane that this terminal shows.
    pub fn tmux_pane(&self) -> Option<PaneId> {
        Some(self.tmux_pane.as_ref()?.pane)
    }

    /// Leaves control mode without a message from tmux, for a stream that is broken.
    pub fn force_end_tmux_control_mode(&mut self, cx: &mut Context<Self>) {
        let Some(control_mode) = &mut self.control_mode else {
            return;
        };
        // The reader thread sees the flag only with the next bytes from the
        // PTY, so the write guard opens here.
        control_mode.force_end.store(true, Ordering::Release);
        control_mode.active.store(false, Ordering::Release);
        control_mode.request(GatewayRequest::ForceEnd);
        if control_mode.session.take().is_some() {
            cx.emit(Event::TmuxSessionChanged);
            cx.notify();
        }
    }

    fn tmux_pane_sink(&self) -> Option<PaneSink> {
        Some(PaneSink {
            term: self.term.clone(),
            events_tx: self.output_events_tx.clone()?,
            parser: OutputParser::new(),
            title_filter: TitleSequenceFilter::default(),
        })
    }

    fn set_tmux_pane_size(&mut self, columns: u32, rows: u32, cx: &mut Context<Self>) {
        let Some(pane) = &mut self.tmux_pane else {
            return;
        };
        if pane.columns == columns && pane.rows == rows {
            return;
        }
        pane.columns = columns;
        pane.rows = rows;
        let bounds = pane.constrain(self.last_content.terminal_bounds);
        self.last_content.terminal_bounds = bounds;
        // Not through the event queue: the queue is handled at the next paint,
        // and a pane in a hidden tmux window gets output without a paint.
        resize(&mut self.term.lock(), bounds);
        cx.emit(Event::Wakeup);
        cx.notify();
    }

    fn set_tmux_pane_info(&mut self, command: &str, path: &str, cx: &mut Context<Self>) {
        let directory = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let title = match (directory.is_empty(), command.is_empty()) {
            (false, false) => format!("{directory} — {command}"),
            (false, true) => directory.to_string(),
            (true, _) => command.to_string(),
        };
        let title = (!title.is_empty()).then_some(title);
        if self.title_override != title {
            self.title_override = title;
            cx.emit(Event::TitleChanged);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxWindow {
    pub id: WindowId,
    pub index: u32,
    pub name: String,
    pub active: bool,
    pub zoomed: bool,
    /// All tiled panes of the window.
    pub layout: WindowLayout,
    /// The panes on the screen. With a zoomed pane, this is only that pane.
    pub visible_layout: WindowLayout,
    pub active_pane: Option<PaneId>,
}

impl TmuxWindow {
    fn from_entry(entry: WindowEntry) -> Option<Self> {
        let layout = WindowLayout::parse(&entry.layout).ok()?;
        let visible_layout = WindowLayout::parse(&entry.visible_layout).ok()?;
        Some(Self {
            id: entry.id,
            index: entry.index,
            name: entry.name,
            active: entry.active,
            zoomed: entry.zoomed,
            active_pane: layout.active_pane,
            layout,
            visible_layout,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TmuxSessionEvent {
    Changed,
    /// Text for the user: an error from tmux, or the output of a command that the user typed.
    Message(String),
}

/// The foreground model of an attached tmux session.
pub struct TmuxSession {
    requests_tx: UnboundedSender<GatewayRequest>,
    pane_config: PaneTerminalConfig,
    name: String,
    attached: bool,
    windows: Vec<TmuxWindow>,
    panes: HashMap<PaneId, Entity<Terminal>>,
    client_size: Option<(u32, u32)>,
    colors: Option<PaneColors>,
    _theme_subscription: Subscription,
}

impl EventEmitter<TmuxSessionEvent> for TmuxSession {}

impl TmuxSession {
    fn new(
        requests_tx: UnboundedSender<GatewayRequest>,
        pane_config: PaneTerminalConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            requests_tx,
            pane_config,
            name: String::new(),
            attached: false,
            windows: Vec::new(),
            panes: HashMap::default(),
            client_size: None,
            colors: None,
            _theme_subscription: cx
                .observe_global::<theme::GlobalTheme>(|this, cx| this.send_colors(cx)),
        }
    }

    /// Gives tmux the terminal colors of the theme, which tmux reports to the programs in the panes.
    fn send_colors(&mut self, cx: &mut Context<Self>) {
        if !self.attached || !cx.has_global::<theme::GlobalTheme>() {
            return;
        }
        let colors = cx.theme().colors();
        let rgb = |color: gpui::Hsla| {
            let rgb = to_vte_rgb(color);
            [rgb.r, rgb.g, rgb.b]
        };
        let colors = PaneColors {
            foreground: rgb(colors.terminal_foreground),
            background: rgb(colors.terminal_background),
        };
        if self.colors != Some(colors) {
            self.colors = Some(colors);
            self.request(GatewayRequest::SetColors(colors));
        }
    }

    /// False until tmux has a session for this client and its version is accepted.
    pub fn is_attached(&self) -> bool {
        self.attached
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The windows of the session in tmux index order.
    pub fn windows(&self) -> &[TmuxWindow] {
        &self.windows
    }

    pub fn window(&self, window: WindowId) -> Option<&TmuxWindow> {
        self.windows.iter().find(|candidate| candidate.id == window)
    }

    pub fn active_window(&self) -> Option<&TmuxWindow> {
        self.windows
            .iter()
            .find(|window| window.active)
            .or_else(|| self.windows.first())
    }

    pub fn pane_terminal(&self, pane: PaneId) -> Option<&Entity<Terminal>> {
        self.panes.get(&pane)
    }

    pub fn send(&self, command: TmuxCommand) {
        self.request(GatewayRequest::Command {
            command: command.to_command_line(),
            show_output: false,
        });
    }

    /// Runs text that the user typed as a tmux command. Its output and errors come back as
    /// [`TmuxSessionEvent::Message`].
    pub fn run_command_line(&self, text: &str) {
        let command = sanitize_command_line(text);
        if !command.is_empty() {
            self.request(GatewayRequest::Command {
                command,
                show_output: true,
            });
        }
    }

    /// Sets the size of this client in cells. All windows of the session get this size.
    pub fn set_client_size(&mut self, columns: u32, rows: u32) {
        if columns == 0 || rows == 0 || self.client_size == Some((columns, rows)) {
            return;
        }
        self.client_size = Some((columns, rows));
        self.request(GatewayRequest::SetClientSize { columns, rows });
    }

    pub fn detach(&self) {
        self.request(GatewayRequest::Detach);
    }

    /// Reads the windows, their layouts, and their active panes from tmux
    /// again, and gives the current window the size of this client again.
    pub fn resync(&self) {
        self.request(GatewayRequest::Resync);
    }

    fn request(&self, request: GatewayRequest) {
        // The gateway is gone when the PTY is closed.
        self.requests_tx.unbounded_send(request).ok();
    }

    fn handle_update(&mut self, update: GatewayUpdate, cx: &mut Context<Self>) {
        match update {
            GatewayUpdate::Started | GatewayUpdate::Ended => return,
            GatewayUpdate::Attached { name } => {
                self.name = name;
                self.attached = true;
                self.send_colors(cx);
            }
            GatewayUpdate::Windows(mut windows) => {
                windows.sort_by_key(|window| window.index);
                self.windows = windows;
                self.reconcile_panes(cx);
            }
            GatewayUpdate::Layout {
                window,
                layout,
                visible_layout,
                zoomed,
            } => {
                let Some(window) = self.window_mut(window) else {
                    return;
                };
                if let Some(active_pane) = layout.active_pane {
                    window.active_pane = Some(active_pane);
                }
                window.layout = layout;
                window.visible_layout = visible_layout;
                window.zoomed = zoomed;
                self.reconcile_panes(cx);
            }
            GatewayUpdate::WindowRenamed { window, name } => {
                let Some(window) = self.window_mut(window) else {
                    return;
                };
                window.name = name;
            }
            GatewayUpdate::ActiveWindow(active) => {
                for window in &mut self.windows {
                    window.active = window.id == active;
                }
            }
            GatewayUpdate::ActivePane { window, pane } => {
                let Some(window) = self.window_mut(window) else {
                    return;
                };
                window.active_pane = Some(pane);
            }
            GatewayUpdate::SessionRenamed(name) => self.name = name,
            GatewayUpdate::PaneInfo {
                pane,
                command,
                path,
            } => {
                if let Some(terminal) = self.panes.get(&pane) {
                    terminal.update(cx, |terminal, cx| {
                        terminal.set_tmux_pane_info(&command, &path, cx);
                    });
                }
            }
            GatewayUpdate::Message(message) => {
                cx.emit(TmuxSessionEvent::Message(message));
                return;
            }
        }
        cx.emit(TmuxSessionEvent::Changed);
        cx.notify();
    }

    fn window_mut(&mut self, window: WindowId) -> Option<&mut TmuxWindow> {
        self.windows
            .iter_mut()
            .find(|candidate| candidate.id == window)
    }

    /// Makes the pane terminals agree with the layouts: one terminal for each
    /// pane, with the grid size that tmux gave it.
    fn reconcile_panes(&mut self, cx: &mut Context<Self>) {
        let mut sizes: HashMap<PaneId, (u32, u32)> = HashMap::default();
        for window in &self.windows {
            // The visible layout comes second, because a zoomed pane has its
            // size there and the size before the zoom in the full layout.
            for layout in [&window.layout, &window.visible_layout] {
                for (pane, geometry) in layout.panes() {
                    sizes.insert(pane, (geometry.width, geometry.height));
                }
            }
        }

        let requests_tx = &self.requests_tx;
        self.panes.retain(|pane, _| {
            let keep = sizes.contains_key(pane);
            if !keep {
                requests_tx
                    .unbounded_send(GatewayRequest::DetachPane(*pane))
                    .ok();
            }
            keep
        });

        for (pane, (columns, rows)) in sizes {
            if let Some(terminal) = self.panes.get(&pane) {
                terminal.update(cx, |terminal, cx| {
                    terminal.set_tmux_pane_size(columns, rows, cx);
                });
                continue;
            }
            let builder = TerminalBuilder::new_tmux_pane(
                pane,
                columns,
                rows,
                &self.pane_config,
                self.requests_tx.clone(),
            );
            let terminal = cx.new(|cx| builder.subscribe(cx));
            if let Some(sink) = terminal.read(cx).tmux_pane_sink() {
                self.request(GatewayRequest::AttachPane {
                    pane,
                    sink,
                    history_limit: self.pane_config.history_limit(),
                });
            }
            self.panes.insert(pane, terminal);
        }
    }
}

/// Where the gateway writes the output of one pane.
pub(crate) struct PaneSink {
    term: Arc<AlacrittyTermLock>,
    events_tx: UnboundedSender<PtyEvent>,
    parser: OutputParser,
    title_filter: TitleSequenceFilter,
}

impl PaneSink {
    fn write(&mut self, bytes: &[u8]) {
        let bytes = self.title_filter.filter(bytes);
        if bytes.is_empty() {
            return;
        }
        let mut term = self.term.lock();
        self.parser.advance(&mut term, &bytes);
    }

    /// Forgets an escape sequence that is not complete. A snapshot starts
    /// with a reset of the emulator, so the rest of an old sequence must not
    /// be joined to it.
    fn reset_parser(&mut self) {
        self.parser = OutputParser::new();
        self.title_filter = TitleSequenceFilter::default();
    }

    /// Gives the emulator the grid size that tmux reported. The gateway does
    /// this in stream order, because the output after a size change is made
    /// for the new size. The pixel size is not known here and not necessary.
    fn resize(&mut self, columns: u32, rows: u32) {
        let bounds = grid_bounds(columns, rows, px(1.), px(1.), gpui::Point::default());
        resize(&mut self.term.lock(), bounds);
    }

    fn wake(&self) {
        // The receiver is gone when the pane terminal is dropped.
        self.events_tx
            .unbounded_send(PtyEvent::Event(TerminalBackendEvent::Wakeup, 0))
            .ok();
    }
}

pub(crate) enum GatewayRequest {
    Command {
        command: String,
        show_output: bool,
    },
    SendKeys {
        pane: PaneId,
        bytes: Vec<u8>,
    },
    AttachPane {
        pane: PaneId,
        sink: PaneSink,
        history_limit: usize,
    },
    DetachPane(PaneId),
    SetClientSize {
        columns: u32,
        rows: u32,
    },
    SetColors(PaneColors),
    Detach,
    Resync,
    ForceEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PaneColors {
    foreground: [u8; 3],
    background: [u8; 3],
}

#[derive(Debug)]
pub(crate) enum GatewayUpdate {
    Started,
    Attached {
        name: String,
    },
    Windows(Vec<TmuxWindow>),
    Layout {
        window: WindowId,
        layout: WindowLayout,
        visible_layout: WindowLayout,
        zoomed: bool,
    },
    WindowRenamed {
        window: WindowId,
        name: String,
    },
    ActiveWindow(WindowId),
    ActivePane {
        window: WindowId,
        pane: PaneId,
    },
    SessionRenamed(String),
    PaneInfo {
        pane: PaneId,
        command: String,
        path: String,
    },
    Message(String),
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    /// Control mode started, but tmux has no session for this client yet. A
    /// one-shot command such as `tmux -CC list-sessions` never gets one, so
    /// the gateway writes nothing in this phase.
    WaitingForSession,
    /// The sync commands are sent. Replies to text that the user typed before
    /// control mode started can come before the reply with the marker.
    Syncing,
    Attached,
    /// The tmux version is too old. The gateway sent `detach-client`.
    Refused,
    Exiting,
}

enum PendingReply {
    Ignore,
    ClientFlags,
    Windows,
    Snapshot {
        pane: PaneId,
        part: SnapshotPart,
    },
    PaneInfo(PaneId),
    ShowErrors,
    /// A command line that the user typed. tmux can answer one line with no
    /// block (a comment), with one block, or with more (a list of commands).
    /// All blocks up to the block with the marker belong to the line.
    UserCommand {
        marker: String,
        output: Vec<Vec<u8>>,
    },
}

enum PaneOutput {
    /// The snapshot commands are sent. Output that arrives now is older than
    /// the snapshot, because tmux sends older output before a reply.
    AwaitingGate,
    /// The output gate of the pane is closed. Output that arrives now is newer
    /// than the snapshot, so it is kept until the snapshot is applied.
    Capturing {
        newer_output: Vec<u8>,
    },
    Live,
}

struct GatewayPane {
    sink: PaneSink,
    output: PaneOutput,
    snapshot: PaneSnapshot,
    snapshot_failed: bool,
    history_limit: usize,
    info_requested: bool,
    needs_wake: bool,
}

struct ReplyBlock {
    own_command: bool,
    lines: Vec<Vec<u8>>,
}

struct Gateway {
    write: Box<dyn FnMut(Vec<u8>) + Send>,
    updates_tx: UnboundedSender<GatewayUpdate>,
    sync_marker: String,
    phase: Phase,
    session_id: Option<SessionId>,
    session_name: String,
    /// One entry for each command that is sent and not answered. tmux answers in order.
    pending_replies: VecDeque<PendingReply>,
    block: Option<ReplyBlock>,
    panes: HashMap<PaneId, GatewayPane>,
    client_size: Option<(u32, u32)>,
    colors: Option<PaneColors>,
    /// tmux waits for an empty line after `%exit` only when the client flag is set.
    wait_exit: bool,
    detach_requested: bool,
    listing_windows: bool,
    list_windows_again: bool,
    force_end: Arc<AtomicBool>,
    /// Text outside the protocol started and has no line end yet.
    partial_text: bool,
    text_started: bool,
    next_command_marker: u64,
}

impl Gateway {
    fn new(
        write: Box<dyn FnMut(Vec<u8>) + Send>,
        updates_tx: UnboundedSender<GatewayUpdate>,
        sync_marker: String,
        force_end: Arc<AtomicBool>,
    ) -> Self {
        Self {
            write,
            updates_tx,
            sync_marker,
            force_end,
            partial_text: false,
            text_started: false,
            next_command_marker: 0,
            phase: Phase::Idle,
            session_id: None,
            session_name: String::new(),
            pending_replies: VecDeque::new(),
            block: None,
            panes: HashMap::default(),
            client_size: None,
            colors: None,
            wait_exit: false,
            detach_requested: false,
            listing_windows: false,
            list_windows_again: false,
        }
    }

    fn reset(&mut self, phase: Phase) {
        self.phase = phase;
        self.session_id = None;
        self.session_name.clear();
        self.pending_replies.clear();
        self.block = None;
        self.panes.clear();
        self.wait_exit = false;
        self.detach_requested = false;
        self.listing_windows = false;
        self.list_windows_again = false;
        self.partial_text = false;
        self.text_started = false;
    }

    fn update(&self, update: GatewayUpdate) {
        // The receiver is gone when the terminal is dropped.
        self.updates_tx.unbounded_send(update).ok();
    }

    fn send(&mut self, command: impl AsRef<str>, reply: PendingReply) {
        let mut line = command.as_ref().as_bytes().to_vec();
        line.push(b'\n');
        (self.write)(line);
        self.pending_replies.push_back(reply);
    }

    fn handle_stream_event(&mut self, event: StreamEvent) {
        self.partial_text = matches!(event, StreamEvent::TextStarted);
        match event {
            StreamEvent::TextStarted => self.text_started = true,
            StreamEvent::Text(line) => {
                // For example the output of `run-shell`, which tmux writes
                // after the reply block of the command.
                if self.phase == Phase::Attached {
                    self.update(GatewayUpdate::Message(
                        String::from_utf8_lossy(&line).into_owned(),
                    ));
                }
            }
            StreamEvent::Started => {
                self.reset(Phase::WaitingForSession);
                self.update(GatewayUpdate::Started);
            }
            StreamEvent::BlockBegin { own_command } => {
                self.block = Some(ReplyBlock {
                    own_command,
                    lines: Vec::new(),
                });
            }
            StreamEvent::BlockLine(line) => {
                if let Some(block) = &mut self.block
                    && block.own_command
                {
                    block.lines.push(line);
                }
            }
            StreamEvent::BlockEnd { is_error } => {
                if let Some(block) = self.block.take()
                    && block.own_command
                {
                    self.handle_reply(block.lines, is_error);
                }
            }
            StreamEvent::Notification(line) => {
                self.handle_notification(Notification::parse(&line));
            }
            StreamEvent::Ended(reason) => {
                if reason == EndReason::BrokenStream && self.phase == Phase::Attached {
                    self.update(GatewayUpdate::Message(
                        "The tmux control stream ended without an exit message.".to_string(),
                    ));
                }
                self.end();
            }
        }
    }

    fn end(&mut self) {
        if self.phase != Phase::Idle {
            self.reset(Phase::Idle);
            self.update(GatewayUpdate::Ended);
        }
    }

    /// True one time after text outside the protocol started.
    fn take_text_started(&mut self) -> bool {
        std::mem::take(&mut self.text_started)
    }

    /// Leaves control mode, because the text that started is not from tmux.
    fn partial_text_timed_out(&mut self) {
        if !self.partial_text || self.phase == Phase::Idle {
            return;
        }
        // The reader thread then gives the text to the terminal with the next
        // bytes from the PTY, and the terminal accepts keys again.
        self.force_end.store(true, Ordering::Release);
        if self.phase == Phase::Attached {
            self.update(GatewayUpdate::Message(
                "The tmux control stream ended without an exit message.".to_string(),
            ));
        }
        self.end();
    }

    fn handle_reply(&mut self, lines: Vec<Vec<u8>>, is_error: bool) {
        match self.phase {
            Phase::Syncing => {
                let marker = format!("{} ", self.sync_marker);
                let version = match lines.as_slice() {
                    [line] if !is_error => std::str::from_utf8(line)
                        .ok()
                        .and_then(|line| line.strip_prefix(&marker))
                        .map(str::to_string),
                    _ => None,
                };
                if let Some(version) = version {
                    self.attach(&version);
                }
            }
            Phase::Attached | Phase::Exiting => {
                if let Some(PendingReply::UserCommand { marker, output }) =
                    self.pending_replies.front_mut()
                {
                    let is_marker = !is_error
                        && matches!(lines.as_slice(), [line] if line == marker.as_bytes());
                    if !is_marker {
                        output.extend(lines);
                        return;
                    }
                    let text = reply_text(output, MAX_MESSAGE_LINES);
                    self.pending_replies.pop_front();
                    if !text.is_empty() {
                        self.update(GatewayUpdate::Message(text));
                    }
                    return;
                }
                let Some(reply) = self.pending_replies.pop_front() else {
                    log::warn!("tmux sent a reply to a command that Zed did not send");
                    return;
                };
                self.handle_pending_reply(reply, lines, is_error);
            }
            Phase::Idle | Phase::WaitingForSession | Phase::Refused => {}
        }
    }

    fn attach(&mut self, version: &str) {
        match TmuxVersion::parse(version) {
            Some(parsed) if parsed < MINIMUM_VERSION => {
                self.phase = Phase::Refused;
                (self.write)(b"detach-client\n".to_vec());
                self.update(GatewayUpdate::Message(format!(
                    "tmux {version} does not support Zed control mode. tmux {MINIMUM_VERSION} or later is necessary."
                )));
                return;
            }
            Some(_) => {}
            None => log::warn!("unknown tmux version {version:?}, control mode continues"),
        }

        self.phase = Phase::Attached;
        if self.detach_requested {
            self.send("detach-client", PendingReply::Ignore);
            return;
        }
        // The layout flag comes before the first window list, so that all
        // layouts that Zed reads have the JSON format.
        self.send(
            format!("refresh-client -f new-layouts,wait-exit,pause-after={PAUSE_AFTER_SECONDS}"),
            PendingReply::ClientFlags,
        );
        if let Some((columns, rows)) = self.client_size {
            self.send(
                format!("refresh-client -C {columns}x{rows}"),
                PendingReply::Ignore,
            );
        }
        self.send(pane_info_subscription_command(), PendingReply::Ignore);
        self.update(GatewayUpdate::Attached {
            name: self.session_name.clone(),
        });
        self.request_window_list();
    }

    fn request_window_list(&mut self) {
        if self.listing_windows {
            self.list_windows_again = true;
            return;
        }
        self.listing_windows = true;
        self.send(LIST_WINDOWS_COMMAND, PendingReply::Windows);
    }

    fn handle_pending_reply(&mut self, reply: PendingReply, lines: Vec<Vec<u8>>, is_error: bool) {
        match reply {
            PendingReply::Ignore => {
                if is_error {
                    log::debug!("tmux command failed: {}", reply_text(&lines, usize::MAX));
                }
            }
            PendingReply::ClientFlags => self.wait_exit = !is_error,
            PendingReply::Windows => {
                self.listing_windows = false;
                if is_error {
                    log::warn!(
                        "tmux list-windows failed: {}",
                        reply_text(&lines, usize::MAX)
                    );
                } else {
                    let windows = lines
                        .iter()
                        .filter_map(|line| WindowEntry::parse(std::str::from_utf8(line).ok()?))
                        .filter_map(TmuxWindow::from_entry)
                        .collect::<Vec<_>>();
                    for window in &windows {
                        self.resize_panes(&window.layout, &window.visible_layout);
                    }
                    self.update(GatewayUpdate::Windows(windows));
                }
                if self.list_windows_again {
                    self.list_windows_again = false;
                    self.request_window_list();
                }
            }
            PendingReply::Snapshot { pane, part } => {
                self.handle_snapshot_part(pane, part, lines, is_error);
            }
            PendingReply::ShowErrors => {
                if is_error {
                    self.update(GatewayUpdate::Message(reply_text(
                        &lines,
                        MAX_MESSAGE_LINES,
                    )));
                }
            }
            PendingReply::PaneInfo(pane) => {
                if let Some(pane) = self.panes.get_mut(&pane) {
                    pane.info_requested = false;
                }
                if !is_error {
                    // A name can have a line break in it. Inside a reply block
                    // that only gives more lines.
                    let text = lines
                        .iter()
                        .map(|line| String::from_utf8_lossy(line))
                        .collect::<Vec<_>>()
                        .join("?");
                    let (command, path) = parse_pane_info(&text);
                    self.update(GatewayUpdate::PaneInfo {
                        pane,
                        command: command.to_string(),
                        path: path.to_string(),
                    });
                }
            }
            // `handle_reply` takes the replies to a user command.
            PendingReply::UserCommand { .. } => {}
        }
    }

    /// Resizes the pane emulators to a layout. The visible layout comes
    /// second, because a zoomed pane has its size there.
    fn resize_panes(&mut self, layout: &WindowLayout, visible_layout: &WindowLayout) {
        for layout in [layout, visible_layout] {
            for (pane, geometry) in layout.panes() {
                if let Some(pane) = self.panes.get_mut(&pane) {
                    pane.sink.resize(geometry.width, geometry.height);
                    pane.needs_wake = true;
                }
            }
        }
    }

    fn request_pane_info(&mut self, pane_id: PaneId) {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if !std::mem::replace(&mut pane.info_requested, true) {
            self.send(pane_info_command(pane_id), PendingReply::PaneInfo(pane_id));
        }
    }

    fn send_colors(&mut self, pane: PaneId) {
        if let Some(colors) = self.colors {
            for command in color_report_commands(pane, colors.foreground, colors.background) {
                self.send(command, PendingReply::Ignore);
            }
        }
    }

    /// Reads the full state of a pane again. tmux discards the output of a
    /// paused pane, so the emulator of Zed is then behind the pane.
    fn resume_paused_pane(&mut self, pane_id: PaneId) {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        pane.output = PaneOutput::AwaitingGate;
        pane.snapshot = PaneSnapshot::default();
        pane.snapshot_failed = false;
        let history_limit = pane.history_limit;
        self.start_snapshot(pane_id, history_limit);
    }

    fn start_snapshot(&mut self, pane: PaneId, history_limit: usize) {
        // One write for all commands: tmux then runs them without pane output between them.
        let mut batch = Vec::new();
        for (part, command) in snapshot_commands(pane, history_limit) {
            batch.extend_from_slice(command.as_bytes());
            batch.push(b'\n');
            self.pending_replies
                .push_back(PendingReply::Snapshot { pane, part });
        }
        (self.write)(batch);
    }

    fn handle_snapshot_part(
        &mut self,
        pane_id: PaneId,
        part: SnapshotPart,
        lines: Vec<Vec<u8>>,
        is_error: bool,
    ) {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if is_error {
            pane.snapshot_failed = true;
        }
        match part {
            SnapshotPart::GateOff => {
                if !is_error {
                    pane.output = PaneOutput::Capturing {
                        newer_output: Vec::new(),
                    };
                }
            }
            SnapshotPart::GateOn => {
                if pane.snapshot_failed {
                    // The pane is gone. A layout change removes its terminal.
                    self.panes.remove(&pane_id);
                    return;
                }
                let snapshot = std::mem::take(&mut pane.snapshot);
                if let Some(state) = &snapshot.state {
                    // The lines of the snapshot are made for this size.
                    pane.sink.resize(state.width, state.height);
                }
                pane.sink.reset_parser();
                pane.sink.write(&snapshot.restore_sequence());
                if let PaneOutput::Capturing { newer_output } =
                    std::mem::replace(&mut pane.output, PaneOutput::Live)
                {
                    pane.sink.write(&newer_output);
                }
                pane.needs_wake = true;
            }
            part => {
                if !is_error {
                    pane.snapshot.set_part(part, lines);
                }
            }
        }
    }

    fn handle_notification(&mut self, notification: Notification) {
        match self.phase {
            Phase::WaitingForSession => match notification {
                Notification::SessionChanged { session, name } => {
                    self.session_id = Some(session);
                    self.session_name = name;
                    self.phase = Phase::Syncing;
                    (self.write)(
                        format!(
                            "{SYNC_COMMAND}\ndisplay-message -p '{} #{{version}}'\n",
                            self.sync_marker
                        )
                        .into_bytes(),
                    );
                }
                Notification::Exit { .. } => self.phase = Phase::Exiting,
                _ => {}
            },
            Phase::Syncing | Phase::Refused | Phase::Exiting => {
                if let Notification::Exit { .. } = notification {
                    self.phase = Phase::Exiting;
                }
            }
            Phase::Attached => self.handle_attached_notification(notification),
            Phase::Idle => {}
        }
    }

    fn handle_attached_notification(&mut self, notification: Notification) {
        match notification {
            Notification::Output { pane, data } => {
                let Some(pane) = self.panes.get_mut(&pane) else {
                    return;
                };
                match &mut pane.output {
                    PaneOutput::AwaitingGate => {}
                    PaneOutput::Capturing { newer_output } => newer_output.extend_from_slice(&data),
                    PaneOutput::Live => {
                        pane.sink.write(&data);
                        pane.needs_wake = true;
                    }
                }
            }
            Notification::LayoutChange {
                window,
                layout,
                visible_layout,
                flags,
            } => {
                // A layout in the old format can arrive before tmux handles the
                // client flags. The window list that follows has the JSON form.
                let (Ok(layout), Ok(visible_layout)) = (
                    WindowLayout::parse(&layout),
                    WindowLayout::parse(&visible_layout),
                ) else {
                    return;
                };
                self.resize_panes(&layout, &visible_layout);
                self.update(GatewayUpdate::Layout {
                    window,
                    layout,
                    visible_layout,
                    zoomed: flags.contains('Z'),
                });
            }
            Notification::WindowsChanged => self.request_window_list(),
            Notification::WindowRenamed { window, name } => {
                self.update(GatewayUpdate::WindowRenamed { window, name });
            }
            Notification::WindowPaneChanged { window, pane } => {
                self.update(GatewayUpdate::ActivePane { window, pane });
            }
            Notification::SessionChanged { session, name } => {
                self.session_id = Some(session);
                self.session_name = name.clone();
                self.update(GatewayUpdate::Attached { name });
                self.request_window_list();
            }
            Notification::SessionRenamed { session, name } => {
                if session.is_none_or(|session| self.is_own_session(session)) {
                    self.session_name = name.clone();
                    self.update(GatewayUpdate::SessionRenamed(name));
                }
            }
            Notification::SessionWindowChanged { session, window } => {
                if self.is_own_session(session) {
                    self.update(GatewayUpdate::ActiveWindow(window));
                }
            }
            Notification::SubscriptionChanged { name, pane, .. } => {
                if name == PANE_INFO_SUBSCRIPTION
                    && let Some(pane) = pane
                {
                    self.request_pane_info(pane);
                }
            }
            Notification::Exit { reason } => {
                self.phase = Phase::Exiting;
                if let Some(reason) = reason {
                    self.update(GatewayUpdate::Message(format!("tmux exited: {reason}")));
                }
                if self.wait_exit {
                    // With the `wait-exit` flag, tmux discards input until this
                    // empty line. Late keys then do not go to the shell.
                    (self.write)(b"\n".to_vec());
                }
            }
            Notification::Pause(pane) => self.resume_paused_pane(pane),
            Notification::Continue(_) | Notification::Other => {}
        }
    }

    /// tmux sends some session notifications to all control clients, also
    /// for the sessions of other clients. A window that a different client
    /// selects in its own session must not change the window of this client.
    fn is_own_session(&self, session: SessionId) -> bool {
        self.session_id == Some(session)
    }

    fn handle_request(&mut self, request: GatewayRequest) {
        match request {
            GatewayRequest::Command {
                command,
                show_output,
            } => {
                if self.phase != Phase::Attached {
                    return;
                }
                if !show_output {
                    self.send(command, PendingReply::ShowErrors);
                    return;
                }
                let marker = format!("{}-{}", self.sync_marker, self.next_command_marker);
                self.next_command_marker += 1;
                (self.write)(format!("{command}\ndisplay-message -p '{marker}'\n").into_bytes());
                self.pending_replies.push_back(PendingReply::UserCommand {
                    marker,
                    output: Vec::new(),
                });
            }
            GatewayRequest::SendKeys { pane, bytes } => {
                if self.phase == Phase::Attached {
                    for command in send_keys_commands(pane, &bytes) {
                        self.send(command, PendingReply::Ignore);
                    }
                }
            }
            GatewayRequest::AttachPane {
                pane,
                sink,
                history_limit,
            } => {
                if self.phase != Phase::Attached {
                    return;
                }
                self.panes.insert(
                    pane,
                    GatewayPane {
                        sink,
                        output: PaneOutput::AwaitingGate,
                        snapshot: PaneSnapshot::default(),
                        snapshot_failed: false,
                        history_limit,
                        info_requested: false,
                        needs_wake: false,
                    },
                );
                self.send_colors(pane);
                self.start_snapshot(pane, history_limit);
                self.request_pane_info(pane);
            }
            GatewayRequest::DetachPane(pane) => {
                self.panes.remove(&pane);
            }
            GatewayRequest::SetClientSize { columns, rows } => {
                self.client_size = Some((columns, rows));
                if self.phase == Phase::Attached {
                    self.send(
                        format!("refresh-client -C {columns}x{rows}"),
                        PendingReply::Ignore,
                    );
                }
            }
            GatewayRequest::SetColors(colors) => {
                self.colors = Some(colors);
                if self.phase == Phase::Attached {
                    let panes = self.panes.keys().copied().collect::<Vec<_>>();
                    for pane in panes {
                        self.send_colors(pane);
                    }
                }
            }
            GatewayRequest::Detach => match self.phase {
                Phase::Attached => self.send("detach-client", PendingReply::Ignore),
                // A command now would be out of order with the sync commands.
                Phase::Syncing => self.detach_requested = true,
                Phase::Idle | Phase::WaitingForSession | Phase::Refused | Phase::Exiting => {}
            },
            GatewayRequest::Resync => {
                if self.phase == Phase::Attached {
                    // With `window-size latest`, a different client takes the
                    // window size when the user types in it. Keys and
                    // `refresh-client -C` of a control client do not take the
                    // size back, but a selection of the current window does.
                    self.send("select-window", PendingReply::Ignore);
                    self.request_window_list();
                }
            }
            GatewayRequest::ForceEnd => self.reset(Phase::Idle),
        }
    }

    fn wake_panes(&mut self) {
        for pane in self.panes.values_mut() {
            if std::mem::take(&mut pane.needs_wake) {
                pane.sink.wake();
            }
        }
    }
}

fn reply_text(lines: &[Vec<u8>], max_lines: usize) -> String {
    let mut text = lines
        .iter()
        .take(max_lines)
        .map(|line| String::from_utf8_lossy(line))
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() > max_lines {
        text.push_str("\n…");
    }
    text
}

/// A value that a program cannot know in advance. A fake control stream, for
/// example from a text file, cannot answer the sync command, so the gateway
/// writes nothing more than the two sync lines to it.
fn new_sync_marker() -> String {
    format!(
        "zed-sync-{:016x}",
        RandomState::new().build_hasher().finish()
    )
}

async fn run_gateway(
    mut gateway: Gateway,
    stream_rx: async_channel::Receiver<StreamEvent>,
    mut requests_rx: UnboundedReceiver<GatewayRequest>,
    executor: BackgroundExecutor,
) {
    let mut stream_rx = std::pin::pin!(stream_rx);
    let mut text_deadline = Fuse::terminated();
    loop {
        futures::select_biased! {
            // Requests first: keys such as ctrl-c must not wait behind the
            // output of a program that prints without a stop.
            request = requests_rx.next() => match request {
                Some(request) => gateway.handle_request(request),
                None => break,
            },
            event = stream_rx.next() => match event {
                Some(event) => gateway.handle_stream_event(event),
                None => break,
            },
            _ = text_deadline => gateway.partial_text_timed_out(),
        }
        // A burst of output then gives one redraw for each pane and not one for each line.
        for _ in 0..MAX_EVENT_BATCH {
            match stream_rx.try_recv() {
                Ok(event) => gateway.handle_stream_event(event),
                Err(_) => break,
            }
        }
        gateway.wake_panes();

        if gateway.take_text_started() {
            text_deadline = executor.timer(PARTIAL_TEXT_TIMEOUT).fuse();
        } else if !gateway.partial_text {
            text_deadline = Fuse::terminated();
        }
    }
    gateway.end();
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use gpui::{TestAppContext, UpdateGlobal as _};
    use parking_lot::Mutex;
    #[cfg(unix)]
    use settings::SettingsStore;

    use super::*;
    #[cfg(unix)]
    use crate::TerminalMode;
    use crate::{
        DEBUG_CELL_WIDTH, DEBUG_LINE_HEIGHT,
        alacritty::{content_text, new_term},
        tmux::ControlModeFilter,
    };

    const MARKER: &str = "zed-sync-test";
    const ONE_PANE: &str =
        r#"{"V":2,"L":{"t":"p","w":20,"h":4,"x":0,"y":0,"a":true,"i":0,"I":"%0"}}"#;
    const TWO_PANES: &str = r#"{"V":2,"L":{"t":"h","w":41,"h":4,"x":0,"y":0,"c":[{"t":"p","w":20,"h":4,"x":0,"y":0,"i":0,"I":"%0"},{"t":"p","w":20,"h":4,"x":21,"y":0,"a":true,"i":1,"I":"%1"}]}}"#;

    struct Harness {
        gateway: Gateway,
        filter: ControlModeFilter,
        written: Arc<Mutex<Vec<Vec<u8>>>>,
        updates_rx: UnboundedReceiver<GatewayUpdate>,
        force_end: Arc<AtomicBool>,
        next_command_number: u32,
    }

    impl Harness {
        fn new() -> Self {
            let written = Arc::new(Mutex::new(Vec::new()));
            let (updates_tx, updates_rx) = unbounded();
            let force_end = Arc::new(AtomicBool::new(false));
            let gateway = Gateway::new(
                Box::new({
                    let written = written.clone();
                    move |bytes| written.lock().push(bytes)
                }),
                updates_tx,
                MARKER.to_string(),
                force_end.clone(),
            );
            Self {
                gateway,
                filter: ControlModeFilter::new(),
                written,
                updates_rx,
                force_end,
                next_command_number: 100,
            }
        }

        /// Feeds bytes as tmux writes them, with CR LF line ends.
        fn receive(&mut self, text: &str) {
            let passthrough = self.receive_with_text(text);
            assert!(passthrough.is_empty(), "unexpected terminal output");
        }

        /// As `receive`, for a stream with text that is not protocol. Gives
        /// the bytes that go to the terminal.
        fn receive_with_text(&mut self, text: &str) -> Vec<u8> {
            let mut passthrough = Vec::new();
            let mut events = Vec::new();
            self.filter.push(
                text.replace('\n', "\r\n").as_bytes(),
                &mut passthrough,
                &mut events,
            );
            for event in events {
                self.gateway.handle_stream_event(event);
            }
            self.gateway.wake_panes();
            passthrough
        }

        fn reply(&mut self, body: &str) {
            self.reply_with("end", body);
        }

        fn error_reply(&mut self, body: &str) {
            self.reply_with("error", body);
        }

        fn reply_with(&mut self, end: &str, body: &str) {
            let number = self.next_command_number;
            self.next_command_number += 1;
            self.receive(&format!("%begin 1 {number} 1\n{body}%{end} 1 {number} 1\n"));
        }

        /// The writes to the PTY since the last call, one string for each write.
        fn written(&mut self) -> Vec<String> {
            std::mem::take(&mut *self.written.lock())
                .into_iter()
                .map(|bytes| String::from_utf8(bytes).unwrap())
                .collect()
        }

        fn updates(&mut self) -> Vec<GatewayUpdate> {
            let mut updates = Vec::new();
            while let Some(Some(update)) = self.updates_rx.next().now_or_never() {
                updates.push(update);
            }
            updates
        }

        fn start(&mut self) {
            self.receive(
                "\x1bP1000p%begin 1 1 0\n%end 1 1 0\n%window-add @0\n%sessions-changed\n%session-changed $0 main\n",
            );
        }

        fn attach(&mut self, version: &str) {
            self.start();
            assert_eq!(
                self.written(),
                vec![format!(
                    "--zed-sync\ndisplay-message -p '{MARKER} #{{version}}'\n"
                )]
            );
            self.error_reply("parse error: unknown command: --zed-sync\n");
            self.reply(&format!("{MARKER} {version}\n"));
        }

        fn attach_with_one_window(&mut self) {
            self.attach("3.8");
            assert_eq!(
                self.written(),
                vec![
                    "refresh-client -f new-layouts,wait-exit,pause-after=5\n".to_string(),
                    format!("{}\n", pane_info_subscription_command()),
                    format!("{LIST_WINDOWS_COMMAND}\n"),
                ]
            );
            self.reply("");
            self.reply("");
            self.reply(&format!("@0 0 1 * {ONE_PANE} {ONE_PANE} zsh\n"));
        }
    }

    struct TestPane {
        term: Arc<AlacrittyTermLock>,
        events_rx: UnboundedReceiver<PtyEvent>,
    }

    impl TestPane {
        fn new(columns: u32, rows: u32) -> (Self, PaneSink) {
            let (events_tx, events_rx) = unbounded();
            let term = new_term(
                &pty_term_config(100, CursorShape::default()),
                grid_bounds(
                    columns,
                    rows,
                    DEBUG_CELL_WIDTH,
                    DEBUG_LINE_HEIGHT,
                    gpui::Point::default(),
                ),
                events_tx.clone(),
                AlternateScroll::Off,
                0,
            );
            let sink = PaneSink {
                term: term.clone(),
                events_tx,
                parser: OutputParser::new(),
                title_filter: TitleSequenceFilter::default(),
            };
            (Self { term, events_rx }, sink)
        }

        /// The lines of the emulator, without the empty lines at the end.
        fn lines(&self) -> Vec<String> {
            let mut lines = content_text(&self.term.lock())
                .lines()
                .map(|line| line.trim_end().to_string())
                .collect::<Vec<_>>();
            while lines.last().is_some_and(|line| line.is_empty()) {
                lines.pop();
            }
            lines
        }

        fn wakeups(&mut self) -> usize {
            let mut count = 0;
            while let Some(Some(event)) = self.events_rx.next().now_or_never() {
                if matches!(event, PtyEvent::Event(TerminalBackendEvent::Wakeup, _)) {
                    count += 1;
                }
            }
            count
        }
    }

    fn attach_pane(harness: &mut Harness, pane: PaneId) -> TestPane {
        let (test_pane, sink) = TestPane::new(20, 4);
        harness.gateway.handle_request(GatewayRequest::AttachPane {
            pane,
            sink,
            history_limit: 100,
        });
        test_pane
    }

    #[test]
    fn attaches_and_lists_windows() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();

        let updates = harness.updates();
        assert!(matches!(updates[0], GatewayUpdate::Started));
        assert!(matches!(&updates[1], GatewayUpdate::Attached { name } if name == "main"));
        let GatewayUpdate::Windows(windows) = &updates[2] else {
            panic!("expected the window list, got {:?}", updates[2]);
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, WindowId(0));
        assert_eq!(windows[0].name, "zsh");
        assert!(windows[0].active);
        assert_eq!(windows[0].active_pane, Some(PaneId(0)));
        assert_eq!(windows[0].layout.panes().len(), 1);
        assert_eq!(updates.len(), 3);
    }

    #[test]
    fn sends_the_client_size_at_attach_and_on_change() {
        let mut harness = Harness::new();
        harness
            .gateway
            .handle_request(GatewayRequest::SetClientSize {
                columns: 80,
                rows: 24,
            });
        assert!(harness.written().is_empty());

        harness.attach("3.9a");
        assert_eq!(
            harness.written()[1],
            "refresh-client -C 80x24\n".to_string()
        );

        harness
            .gateway
            .handle_request(GatewayRequest::SetClientSize {
                columns: 100,
                rows: 30,
            });
        assert_eq!(harness.written(), vec!["refresh-client -C 100x30\n"]);
    }

    #[test]
    fn restores_a_pane_and_keeps_output_in_order() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        let mut pane = attach_pane(&mut harness, PaneId(0));

        let written = harness.written();
        assert_eq!(written.len(), 2, "the snapshot commands must be one write");
        assert!(
            written[0].starts_with("refresh-client -A '%0:continue'\nrefresh-client -A '%0:off'\n")
        );
        assert!(written[0].ends_with("refresh-client -A '%0:on'\n"));
        assert_eq!(written[0].lines().count(), 9);
        assert_eq!(written[1], format!("{}\n", pane_info_command(PaneId(0))));

        // Older than the snapshot: tmux sends it before the reply to the gate command.
        harness.receive("%output %0 stale\\015\\012\n");
        harness.reply("");
        harness.receive("%output %0 also stale\n");
        harness.reply("");
        harness.reply("old 1\nold 2\n");
        harness.reply("\n");
        // Newer than the snapshot: tmux sent it after the gate opened again.
        harness.receive("%output %0 new\n");
        harness.reply("$ ls\nfile\n$ \n\n");
        harness.reply("2 2 0 3 0 0 0 1 0 0 0 1 0 0 0 0 0 0 0 20 4 2 8,16\n");
        harness.reply("$ ls\nfile\n$ \n\n");
        harness.reply("\n");
        assert!(pane.lines().iter().all(|line| line.is_empty()));
        assert_eq!(pane.wakeups(), 0);

        harness.reply("");
        assert_eq!(
            pane.lines(),
            vec!["old 1", "old 2", "$ ls", "file", "$ new"]
        );
        assert_eq!(pane.wakeups(), 1);

        harness.receive("%output %0 er\\015\\012\n%output %0 done\n%output %9 other pane\n");
        assert_eq!(
            pane.lines(),
            vec!["old 1", "old 2", "$ ls", "file", "$ newer", "done"]
        );
        assert_eq!(pane.wakeups(), 1);
    }

    fn complete_snapshot(harness: &mut Harness, screen: &str) {
        harness.reply("");
        harness.reply("");
        harness.reply("\n");
        harness.reply("\n");
        harness.reply(&format!("{screen}\n"));
        harness.reply("0 0 0 3 0 0 0 1 0 0 0 1 0 0 0 0 0 0 0 20 4 0 8,16\n");
        harness.reply(&format!("{screen}\n"));
        harness.reply("\n");
        harness.reply("");
    }

    #[test]
    fn reads_a_paused_pane_again() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        let pane = attach_pane(&mut harness, PaneId(0));
        harness.written();
        complete_snapshot(&mut harness, "first");
        harness.reply("zsh|/home/me\n");
        harness.receive("%extended-output %0 12 : \\015\\012more\n");
        assert_eq!(pane.lines(), vec!["first", "more"]);

        // tmux discards the output of a paused pane, so the emulator is then behind.
        harness.receive("%pause %0\n");
        let written = harness.written();
        assert_eq!(written.len(), 1);
        assert!(
            written[0].starts_with("refresh-client -A '%0:continue'\nrefresh-client -A '%0:off'\n")
        );

        harness.receive("%continue %0\n%extended-output %0 0 : older than the snapshot\n");
        complete_snapshot(&mut harness, "second");
        assert_eq!(pane.lines(), vec!["second"]);
    }

    #[test]
    fn reports_the_colors_for_each_pane() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        let colors = |value| PaneColors {
            foreground: [value; 3],
            background: [0; 3],
        };
        harness
            .gateway
            .handle_request(GatewayRequest::SetColors(colors(0xff)));
        assert!(harness.written().is_empty());

        let _pane = attach_pane(&mut harness, PaneId(3));
        let written = harness.written();
        assert_eq!(
            written[0],
            "refresh-client -r \"%3:\\033]10;rgb:ffff/ffff/ffff\\007\"\n"
        );
        assert_eq!(
            written[1],
            "refresh-client -r \"%3:\\033]11;rgb:0000/0000/0000\\007\"\n"
        );
        assert!(written[2].starts_with("refresh-client -A '%3:continue'\n"));

        harness
            .gateway
            .handle_request(GatewayRequest::SetColors(colors(0x80)));
        assert_eq!(harness.written().len(), 2);
    }

    // Recorded from tmux 3.6 for a pane of 40 columns and 8 rows: the replies
    // to the snapshot commands between the two gate commands, in order.
    const MAIN_SCREEN_SNAPSHOT: [&[u8]; 6] = [
        b"$ seq 1 9; printf '\\033[31mred\\033[0m \\033[1;4mbold\\033[0m\\ttab\\n'; echo 0123456789012345678901234567890123456789abcdefghij\n1\n2\n3\n4\n5",
        b"",
        b"6         \n7         \n8         \n9         \n\x1b[31mred\x1b[39m \x1b[1;4mbold\x1b[0m\x09tab \n0123456789012345678901234567890123456789\nabcdefghij          \n$         ",
        b"2 7 0 7 0 4294967295 4294967295 1 0 0 0 1 0 0 0 0 0 0  40 8 9 8,16,24,32",
        b"6\n7\n8\n9\n\x1b[31mred\x1b[39m \x1b[1;4mbold\x1b[0m\x09tab\n0123456789012345678901234567890123456789abcdefghij\n$ ",
        b"",
    ];
    const ALTERNATE_SCREEN_SNAPSHOT: [&[u8]; 6] = [
        b"$ seq 1 9; printf '\\033[?1049h\\033[H\\033[44mbar\\033[K\\033[0m\\033[2;5r\\033[?1h\\033[?2004h\\033[4;3Halt text\\033[?25l\\033[3'; sleep 6\n1\n2",
        b"3\n4\n5\n6\n7\n8\n9\n",
        b"\x1b[44mbar                                     \n\n\n\x1b[49m  alt text          \n\n\n\n",
        b"10 3 1 4 1 0 7 0 0 1 0 1 0 0 0 0 0 0  40 8 6 8,16,24,32",
        b"\x1b[44mbar\n\n\n\x1b[49m  alt text\n\n\n\n",
        b"\\033[3",
    ];

    fn restore_recorded_snapshot(replies: [&[u8]; 6]) -> (TestPane, PaneSink) {
        let (pane, mut sink) = TestPane::new(40, 8);
        let mut snapshot = PaneSnapshot::default();
        let commands = snapshot_commands(PaneId(0), 100);
        // The first two commands are the commands before the captures.
        for ((part, _), reply) in commands.iter().skip(2).zip(replies) {
            let lines = reply.split(|&byte| byte == b'\n').map(<[u8]>::to_vec);
            snapshot.set_part(*part, lines.collect());
        }
        sink.write(&snapshot.restore_sequence());
        (pane, sink)
    }

    #[test]
    fn restores_a_recorded_main_screen() {
        let (pane, mut sink) = restore_recorded_snapshot(MAIN_SCREEN_SNAPSHOT);
        // The same lines as `capture-pane -p -J` gave for the pane.
        let mut expected = vec![
            "$ seq 1 9; printf '\\033[31mred\\033[0m \\033[1;4mbold\\033[0m\\ttab\\n'; echo 0123456789012345678901234567890123456789abcdefghij".to_string(),
        ];
        expected.extend((1..=9).map(|number| number.to_string()));
        expected.extend([
            "red bold\ttab".to_string(),
            "0123456789012345678901234567890123456789abcdefghij".to_string(),
            "$".to_string(),
        ]);
        assert_eq!(pane.lines(), expected);

        // The cursor is after the prompt.
        sink.write(b"X");
        assert_eq!(pane.lines().last().map(String::as_str), Some("$ X"));
    }

    #[test]
    fn restores_a_recorded_alternate_screen() {
        let (pane, mut sink) = restore_recorded_snapshot(ALTERNATE_SCREEN_SNAPSHOT);
        assert_eq!(pane.lines(), vec!["bar", "", "", "  alt text"]);

        // The program wrote `ESC [ 3` and no more. These bytes complete the
        // sequence, and the letter then shows the cursor position.
        sink.write(b"mY");
        assert_eq!(pane.lines(), vec!["bar", "", "", "  alt textY"]);

        // The scroll region is rows 2 to 5: a line feed in its last row moves
        // only these rows.
        sink.write(b"\x1b[5;1H\n");
        assert_eq!(pane.lines(), vec!["bar", "", "  alt textY"]);

        // The main screen and its history are below the alternate screen.
        sink.write(b"\x1b[?1049l");
        let lines = pane.lines();
        assert_eq!(lines.len(), 10);
        assert!(lines[0].starts_with("$ seq 1 9; printf"));
        assert_eq!(
            lines[1..],
            (1..=9).map(|number| number.to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn drops_a_pane_whose_snapshot_fails() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        let pane = attach_pane(&mut harness, PaneId(5));
        // Nine snapshot commands and the query for the names of the pane.
        for _ in 0..10 {
            harness.error_reply("can't find pane: %5\n");
        }
        harness.receive("%output %5 text\n");
        assert!(pane.lines().iter().all(|line| line.is_empty()));
        assert!(harness.gateway.panes.is_empty());
    }

    #[test]
    fn sends_keys_and_commands_only_while_attached() {
        let mut harness = Harness::new();
        let send_keys = || GatewayRequest::SendKeys {
            pane: PaneId(0),
            bytes: b"ls\r".to_vec(),
        };
        harness.gateway.handle_request(send_keys());
        harness.start();
        harness.written();
        harness.gateway.handle_request(send_keys());
        assert!(harness.written().is_empty());

        harness.error_reply("parse error: unknown command: --zed-sync\n");
        harness.reply(&format!("{MARKER} 3.8\n"));
        harness.written();
        harness.gateway.handle_request(send_keys());
        harness.gateway.handle_request(GatewayRequest::Command {
            command: "split-window -h".to_string(),
            show_output: false,
        });
        assert_eq!(
            harness.written(),
            vec!["send-keys -H -t %0 6c 73 0d\n", "split-window -h\n"]
        );
    }

    #[test]
    fn skips_replies_to_text_typed_before_control_mode() {
        let mut harness = Harness::new();
        harness.start();
        harness.written();
        // The user typed `ls` and Enter before the gateway took the PTY.
        harness.reply("0: zsh (1 panes)\n");
        harness.error_reply("parse error: unknown command: --zed-sync\n");
        assert!(harness.written().is_empty());
        harness.reply(&format!("{MARKER} 3.8\n"));
        assert_eq!(harness.written().len(), 3);
    }

    #[test]
    fn refuses_an_old_tmux_version() {
        let mut harness = Harness::new();
        harness.attach("3.7c");
        assert_eq!(harness.written(), vec!["detach-client\n"]);
        let updates = harness.updates();
        assert!(matches!(
            &updates[1],
            GatewayUpdate::Message(message) if message.contains("tmux 3.7c") && message.contains("3.8")
        ));
        assert_eq!(updates.len(), 2);

        harness.reply("");
        harness.receive("%layout-change @0 x x *\n%exit\n\x1b\\");
        assert!(harness.written().is_empty());
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Ended]
        ));
    }

    #[test]
    fn writes_nothing_to_a_one_shot_command() {
        let mut harness = Harness::new();
        harness.receive("\x1bP1000p%begin 1 1 0\n0: zsh (1 panes)\n%end 1 1 0\n%exit\n\x1b\\");
        assert!(harness.written().is_empty());
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Started, GatewayUpdate::Ended]
        ));
    }

    #[test]
    fn writes_only_the_sync_lines_to_a_stream_that_cannot_answer() {
        let mut harness = Harness::new();
        harness.start();
        assert_eq!(harness.written().len(), 1);
        // A stream from a text file can hold replies, but not the marker.
        harness.reply("zed-sync-guess 3.8\n");
        harness.reply("3.8\n");
        harness.receive("%layout-change @0 x x *\n%output %0 text\n");
        harness.gateway.handle_request(GatewayRequest::Command {
            command: "kill-server".to_string(),
            show_output: false,
        });
        assert!(harness.written().is_empty());
    }

    #[test]
    fn follows_window_and_layout_changes() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        harness.written();
        harness.updates();

        harness.receive(&format!(
            "%window-pane-changed @0 %1\n%layout-change @0 {TWO_PANES} {TWO_PANES} *\n%layout-change @0 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *\n"
        ));
        let updates = harness.updates();
        assert!(matches!(
            updates[0],
            GatewayUpdate::ActivePane {
                window: WindowId(0),
                pane: PaneId(1)
            }
        ));
        let GatewayUpdate::Layout { layout, zoomed, .. } = &updates[1] else {
            panic!("expected a layout, got {:?}", updates[1]);
        };
        assert_eq!(layout.panes().len(), 2);
        assert!(!zoomed);
        assert_eq!(updates.len(), 2, "a layout in the old format is ignored");

        // tmux sends an add and a close for a window that only moves.
        harness.receive("%window-add @1\n%session-window-changed $0 @1\n%window-close @1\n");
        assert_eq!(harness.written(), vec![format!("{LIST_WINDOWS_COMMAND}\n")]);
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::ActiveWindow(WindowId(1))]
        ));

        // A different client changes the window or the name of its own session.
        harness.receive("%session-window-changed $1 @0\n%session-renamed $1 other\n");
        assert!(harness.written().is_empty());
        let updates = harness.updates();
        assert!(
            updates.is_empty(),
            "the notifications of a different session are ignored, got {updates:?}"
        );
        harness.reply(&format!(
            "@0 0 0 - {TWO_PANES} {TWO_PANES} zsh\n@1 1 1 * {ONE_PANE} {ONE_PANE} my win\n"
        ));
        assert_eq!(
            harness.written(),
            vec![format!("{LIST_WINDOWS_COMMAND}\n")],
            "one more list for the events that came while the first was in flight"
        );
        let updates = harness.updates();
        let [GatewayUpdate::Windows(windows)] = updates.as_slice() else {
            panic!("expected the window list, got {updates:?}");
        };
        assert_eq!(windows[1].name, "my win");
    }

    #[test]
    fn resync_selects_the_current_window_and_lists_the_windows() {
        let mut harness = Harness::new();
        harness.gateway.handle_request(GatewayRequest::Resync);
        assert!(
            harness.written().is_empty(),
            "nothing is written before tmux has a session"
        );

        harness.attach_with_one_window();
        harness.written();
        harness.updates();

        harness.gateway.handle_request(GatewayRequest::Resync);
        assert_eq!(
            harness.written(),
            vec![
                "select-window\n".to_string(),
                format!("{LIST_WINDOWS_COMMAND}\n"),
            ]
        );
        harness.reply("");
        harness.reply(&format!("@0 0 1 * {TWO_PANES} {TWO_PANES} zsh\n"));
        let updates = harness.updates();
        let [GatewayUpdate::Windows(windows)] = updates.as_slice() else {
            panic!("expected the window list, got {updates:?}");
        };
        assert_eq!(windows[0].layout.panes().len(), 2);
        assert_eq!(windows[0].active_pane, Some(PaneId(1)));
    }

    #[test]
    fn reports_pane_info_and_command_results() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        let _pane = attach_pane(&mut harness, PaneId(0));
        complete_snapshot(&mut harness, "$ ");
        harness.reply("zsh|/home/me\n");
        harness.written();
        assert!(matches!(
            harness.updates().last(),
            Some(GatewayUpdate::PaneInfo { pane: PaneId(0), command, path })
                if command == "zsh" && path == "/home/me"
        ));

        // The subscription has only numbers and is a trigger. The names come
        // in a reply block, where a line break in a name adds no notification.
        harness.receive(
            "%subscription-changed zed-pane $0 @0 0 %0 : 3 12 4 0\n%subscription-changed zed-pane $0 @0 0 %0 : 3 12 5 0\n%subscription-changed zed-pane $0 @0 0 %7 : 1 1 1 1\n",
        );
        assert_eq!(
            harness.written(),
            vec![format!("{}\n", pane_info_command(PaneId(0)))],
            "one query at a time, and none for a pane that Zed does not show"
        );
        harness.reply("vim|/home/me/a\n%exit\n");
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::PaneInfo { pane: PaneId(0), command, path }]
                if command == "vim" && path == "/home/me/a?%exit"
        ));

        let command = |show_output| GatewayRequest::Command {
            command: "last-window".to_string(),
            show_output,
        };
        harness.gateway.handle_request(command(false));
        harness.reply("ignored output\n");
        assert!(harness.updates().is_empty());

        harness.gateway.handle_request(command(false));
        harness.error_reply("no last window\n");
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Message(message)] if message == "no last window"
        ));
    }

    #[test]
    fn keeps_replies_in_step_after_a_command_line_of_the_user() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        harness.written();
        harness.updates();
        let user_command = |command: &str| GatewayRequest::Command {
            command: command.to_string(),
            show_output: true,
        };

        // tmux gives one reply block for each command of a list.
        harness
            .gateway
            .handle_request(user_command("display-message -p a ; bogus"));
        assert_eq!(
            harness.written(),
            vec![format!(
                "display-message -p a ; bogus\ndisplay-message -p '{MARKER}-0'\n"
            )]
        );
        harness.reply("a\n");
        harness.error_reply("unknown command: bogus\n");
        assert!(harness.updates().is_empty());
        harness.reply(&format!("{MARKER}-0\n"));
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Message(message)] if message == "a\nunknown command: bogus"
        ));

        // tmux gives no reply block for a line that is only a comment.
        harness.gateway.handle_request(user_command("# comment"));
        harness.reply(&format!("{MARKER}-1\n"));
        assert!(harness.updates().is_empty());

        // The reply to the next command goes to that command.
        harness.gateway.handle_request(GatewayRequest::Command {
            command: "last-window".to_string(),
            show_output: false,
        });
        harness.error_reply("no last window\n");
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Message(message)] if message == "no last window"
        ));
    }

    #[test]
    fn answers_exit_with_an_empty_line_when_tmux_waits_for_it() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        harness.written();
        harness.updates();

        harness.gateway.handle_request(GatewayRequest::Detach);
        assert_eq!(harness.written(), vec!["detach-client\n"]);
        harness.reply("");
        harness.receive("%exit\n");
        assert_eq!(harness.written(), vec!["\n"]);
        assert!(harness.updates().is_empty());

        harness.receive("\x1b\\");
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Ended]
        ));
        harness.gateway.handle_request(GatewayRequest::SendKeys {
            pane: PaneId(0),
            bytes: b"x".to_vec(),
        });
        assert!(harness.written().is_empty());
    }

    #[test]
    fn leaves_control_mode_when_text_gets_no_line_end() {
        let mut harness = Harness::new();
        harness.attach_with_one_window();
        harness.updates();

        // tmux writes the output of `run-shell` after the reply block, as whole lines.
        assert_eq!(harness.receive_with_text("hello\n"), b"hello\r\n");
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Message(message)] if message == "hello"
        ));
        assert!(harness.gateway.take_text_started());
        harness.gateway.partial_text_timed_out();
        assert!(harness.updates().is_empty());
        assert!(!harness.force_end.load(Ordering::Acquire));

        // The tmux client is gone, and the prompt of the shell has no line end.
        assert_eq!(
            harness.receive_with_text("Connection closed.\n$ "),
            b"Connection closed.\r\n"
        );
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Message(message)] if message == "Connection closed."
        ));
        assert!(harness.gateway.take_text_started());
        harness.gateway.partial_text_timed_out();
        assert!(matches!(
            harness.updates().as_slice(),
            [GatewayUpdate::Message(_), GatewayUpdate::Ended]
        ));
        assert!(harness.force_end.load(Ordering::Acquire));
    }

    /// Plays the tmux side of a session on a real PTY. It answers the commands
    /// of the gateway in order, so the test fails if Zed writes anything else.
    #[cfg(unix)]
    const SCRIPTED_TMUX: &str = r#"
stty raw -echo
layout='{"V":2,"L":{"t":"p","w":20,"h":4,"x":0,"y":0,"a":true,"i":0,"I":"%0"}}'
number=10
begin() {
    number=$((number + 1))
    printf '%%begin 1 %s 1\r\n' "$number"
}
reply() {
    begin
    for line in "$@"; do printf '%s\r\n' "$line"; done
    printf '%%end 1 %s 1\r\n' "$number"
}
printf 'before\r\n\033P1000p%%begin 1 1 0\r\n%%end 1 1 0\r\n%%session-changed $0 main\r\n'
while IFS= read -r line; do
    case "$line" in
        --zed-sync)
            begin
            printf 'parse error\r\n%%error 1 %s 1\r\n' "$number" ;;
        "display-message -p 'zed-sync-"*)
            marker=${line#*\'}
            reply "${marker%% *} 3.8" ;;
        list-windows*)
            reply "@0 0 1 * $layout $layout zsh" ;;
        "display-message -p -t %"[0-9]" '#{pane_current_command}"*)
            reply "zsh|/home/me" ;;
        "display-message -p -t"*)
            reply "0 1 0 3 0 0 0 1 0 0 0 1 0 0 0 0 0 0 0 20 4 0 8,16" ;;
        "capture-pane -p -e -N"*|"capture-pane -p -e -J -t %"[0-9])
            reply "restored" "" "" "" ;;
        capture-pane*)
            reply "" ;;
        "refresh-client -A '%0:on'")
            reply
            printf '%%output %%0 \033kzsh\033\\134live\\015\\012\r\n' ;;
        "refresh-client -r "*)
            reply
            colors="$colors${line#*]}" ;;
        send-keys*)
            reply
            printf '%%output %%0 got:%s\\015\\012colors:%s\\015\\012\r\n' "$line" "$colors" ;;
        detach-client)
            reply
            printf '%%exit\r\n'
            IFS= read -r empty
            printf '\033\\after-exit\r\n'
            break ;;
        *)
            reply ;;
    esac
done
sleep 2
"#;

    #[cfg(unix)]
    async fn wait_until(
        cx: &mut TestAppContext,
        what: &str,
        mut condition: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        for _ in 0..500 {
            if condition(cx) {
                return;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        panic!("timed out waiting for {what}");
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_control_mode_on_a_real_pty(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().tmux_control_mode = Some(true);
                });
            });
        });

        let builder = cx
            .update(|cx| {
                TerminalBuilder::new(
                    None,
                    TerminalMode::interactive(),
                    task::Shell::WithArguments {
                        program: "sh".to_string(),
                        args: vec!["-c".to_string(), SCRIPTED_TMUX.to_string()],
                        title_override: None,
                    },
                    HashMap::default(),
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    vec![],
                    Duration::ZERO,
                    false,
                    0,
                    cx,
                    vec![],
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));

        wait_until(cx, "the tmux session", |cx| {
            terminal.read_with(cx, |terminal, cx| {
                terminal
                    .tmux_session()
                    .is_some_and(|session| session.read(cx).pane_terminal(PaneId(0)).is_some())
            })
        })
        .await;
        let session =
            terminal.read_with(cx, |terminal, _| terminal.tmux_session().cloned().unwrap());
        let pane = session.read_with(cx, |session, _| {
            assert!(session.is_attached());
            assert_eq!(session.name(), "main");
            assert_eq!(session.windows().len(), 1);
            assert_eq!(session.windows()[0].name, "zsh");
            session.pane_terminal(PaneId(0)).cloned().unwrap()
        });
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.tmux_pane(), Some(PaneId(0)));
            assert_eq!(pane.last_content.terminal_bounds.num_columns(), 20);
            assert_eq!(pane.last_content.terminal_bounds.num_lines(), 4);
        });

        wait_until(cx, "the restored pane and its live output", |cx| {
            let content = pane.read_with(cx, |pane, _| pane.get_content());
            content.contains("restored") && content.contains("live")
        })
        .await;

        // Keys for the gateway terminal must not reach tmux, which would read them as a command.
        terminal.update(cx, |terminal, _| terminal.input(b"kill-server\r".to_vec()));
        pane.update(cx, |pane, _| pane.input(b"hi\r".to_vec()));
        wait_until(cx, "the keys of the pane", |cx| {
            pane.read_with(cx, |pane, _| pane.get_content())
                .replace('\n', "")
                .contains("got:send-keys -H -t %0 68 69 0d")
        })
        .await;
        let content = pane.read_with(cx, |pane, _| pane.get_content());
        // The screen title sequence before `live` is not shown as text.
        assert!(!content.contains("zsh"), "{content}");
        assert_eq!(pane.read_with(cx, |pane, _| pane.title(true)), "me — zsh");
        // tmux got the foreground and the background color of the theme for the pane.
        assert!(content.contains("colors:10;rgb:"), "{content}");
        assert!(content.replace('\n', "").contains("11;rgb:"), "{content}");

        session.read_with(cx, |session, _| session.detach());
        wait_until(cx, "the end of control mode", |cx| {
            terminal.read_with(cx, |terminal, _| terminal.tmux_session().is_none())
        })
        .await;
        wait_until(cx, "the shell output after control mode", |cx| {
            terminal
                .read_with(cx, |terminal, _| terminal.get_content())
                .contains("after-exit")
        })
        .await;
        let content = terminal.read_with(cx, |terminal, _| terminal.get_content());
        assert!(content.contains("before"), "{content}");
        assert!(
            !content.contains('%'),
            "the control stream reached the emulator: {content}"
        );
    }
}
