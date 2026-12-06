//! The view of a tmux session inside a terminal tab.
//!
//! tmux owns the windows, the panes, and the layout. This view sends a tmux
//! command for each user action and draws the state that tmux reports back, so
//! it never changes the layout by itself.

use std::cmp::Ordering;

use collections::{HashMap, HashSet};
use editor::{Editor, EditorEvent, actions::SelectAll};
use gpui::{
    Action, AnyElement, App, Bounds, ClickEvent, Context, DragMoveEvent, Entity, EventEmitter,
    FocusHandle, Focusable, Pixels, Point, Render, Size, Stateful, Subscription, WeakEntity,
    Window, actions, canvas, div, px,
};
use project::Project;
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{ClosePosition, Settings};
use terminal::{
    Event as TerminalEvent, Terminal,
    terminal_settings::TerminalSettings,
    tmux::{Direction, LayoutCell, PaneId, SplitDirection, TmuxCommand, WindowId},
    tmux_session::{TmuxSession, TmuxSessionEvent, TmuxWindow},
};
use ui::{IconButtonShape, Tab, TabBar, TabCloseSide, TabPosition, Tooltip, prelude::*};
use workspace::{Toast, Workspace, item::ItemSettings, notifications::NotificationId};

use crate::TerminalView;

actions!(
    tmux,
    [
        /// Creates a new tmux window.
        NewWindow,
        /// Splits the active tmux pane into a left and a right pane.
        SplitWindowHorizontally,
        /// Splits the active tmux pane into a top and a bottom pane.
        SplitWindowVertically,
        /// Closes the active tmux pane and stops the program in it.
        KillPane,
        /// Closes the active tmux window and stops the programs in it.
        KillWindow,
        /// Selects the next tmux window.
        NextWindow,
        /// Selects the previous tmux window.
        PreviousWindow,
        /// Selects the tmux window that was active before the current one.
        LastWindow,
        /// Selects the tmux pane to the left of the active pane.
        SelectPaneLeft,
        /// Selects the tmux pane to the right of the active pane.
        SelectPaneRight,
        /// Selects the tmux pane above the active pane.
        SelectPaneUp,
        /// Selects the tmux pane below the active pane.
        SelectPaneDown,
        /// Selects the next tmux pane of the window.
        SelectNextPane,
        /// Selects the tmux pane that was active before the current one.
        LastPane,
        /// Makes the active tmux pane fill the window, or restores the layout.
        ResizePaneZoom,
        /// Moves the border of the active tmux pane one cell to the left.
        ResizePaneLeft,
        /// Moves the border of the active tmux pane one cell to the right.
        ResizePaneRight,
        /// Moves the border of the active tmux pane one cell up.
        ResizePaneUp,
        /// Moves the border of the active tmux pane one cell down.
        ResizePaneDown,
        /// Swaps the active tmux pane with the previous pane.
        SwapPaneUp,
        /// Swaps the active tmux pane with the next pane.
        SwapPaneDown,
        /// Moves the active tmux pane to a new window.
        BreakPane,
        /// Arranges the panes of the tmux window in the next preset layout.
        NextLayout,
        /// Rotates the positions of the panes in the tmux window.
        RotateWindow,
        /// Renames the active tmux window.
        RenameWindow,
        /// Renames the tmux session.
        RenameSession,
        /// Detaches from the tmux session. The session continues on the server.
        DetachClient,
        /// Opens a prompt for a tmux command.
        CommandPrompt,
        /// Reads the tmux windows and panes again, and fits the current tmux window to the terminal tab.
        Resync,
        /// Leaves tmux control mode in this terminal when the control stream is broken.
        ForceQuit,
    ]
);

/// Selects the tmux window with the given index.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = tmux)]
#[serde(deny_unknown_fields)]
pub struct SelectWindow {
    pub index: u32,
}

pub(crate) enum TmuxViewEvent {
    ActivePaneChanged,
    ActivePaneWakeup,
    TitleChanged,
}

struct PaneView {
    view: Entity<TerminalView>,
    terminal: Entity<Terminal>,
    _subscriptions: Vec<Subscription>,
}

enum PromptKind {
    RenameWindow(WindowId),
    RenameSession,
    Command,
}

struct Prompt {
    kind: PromptKind,
    editor: Entity<Editor>,
    _subscription: Subscription,
}

/// The layout engine rounds element bounds to device pixels. A pane box gets
/// this much more than its grid, so that the rounding cannot cut the last
/// column or the last row.
const PANE_SLACK: Pixels = px(1.);

const DIVIDER_HANDLE_SIZE: Pixels = px(5.);

#[derive(Clone)]
struct DraggedTmuxWindow {
    window: WindowId,
    index: usize,
    name: String,
}

impl Render for DraggedTmuxWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Tab::new("dragged-tmux-window")
            .toggle_state(true)
            .child(tab_label(self.name.clone(), true))
    }
}

#[derive(Clone)]
struct DraggedTmuxPane {
    pane: PaneId,
    title: String,
}

impl Render for DraggedTmuxPane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Tab::new("dragged-tmux-pane")
            .toggle_state(true)
            .child(title_label(self.title.clone(), true))
    }
}

/// Where a dragged pane goes in relation to the pane under the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropZone {
    /// The two panes change places.
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

impl DropZone {
    fn at(bounds: Bounds<Pixels>, position: Point<Pixels>) -> Self {
        let x = (position.x - bounds.left()) / bounds.size.width;
        let y = (position.y - bounds.top()) / bounds.size.height;
        if (0.25..=0.75).contains(&x) && (0.25..=0.75).contains(&y) {
            return Self::Center;
        }
        let edges = [
            (x, Self::Left),
            (1. - x, Self::Right),
            (y, Self::Top),
            (1. - y, Self::Bottom),
        ];
        edges
            .into_iter()
            .min_by(|(distance, _), (other_distance, _)| distance.total_cmp(other_distance))
            .map_or(Self::Center, |(_, zone)| zone)
    }
}

/// The drag of the border between two cells of a split.
#[derive(Clone)]
struct DraggedDivider {
    /// The pane for `resize-pane`. tmux resizes the nearest cell around this
    /// pane that is in a split of the given direction.
    target: PaneId,
    direction: SplitDirection,
    start_size: u32,
    max_size: u32,
    /// False when the target is in the cell after the border, so the cell
    /// becomes smaller when the pointer moves right or down.
    grows_with_pointer: bool,
}

impl DraggedDivider {
    fn between(
        previous: &LayoutCell,
        next: &LayoutCell,
        next_is_last: bool,
        direction: SplitDirection,
    ) -> Option<Self> {
        let size = |cell: &LayoutCell| match direction {
            SplitDirection::LeftRight => cell.geometry().width,
            SplitDirection::TopBottom => cell.geometry().height,
        };
        let max_size = (size(previous) + size(next)).saturating_sub(1).max(1);
        let (cell, grows_with_pointer) = match resize_target(previous, direction) {
            Some(target) => ((target, previous), true),
            // tmux moves the border after a cell, and only for the last cell
            // of a split the border before it. A pane in a cell that is not
            // the last one would thus move a different border.
            None if next_is_last => ((resize_target(next, direction)?, next), false),
            None => return None,
        };
        Some(Self {
            target: cell.0,
            direction,
            start_size: size(cell.1),
            max_size,
            grows_with_pointer,
        })
    }
}

impl Render for DraggedDivider {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

struct DividerDrag {
    start_position: Pixels,
    last_size: u32,
}

/// Finds a pane that `resize-pane` can use to resize `cell` in a split of `direction`.
///
/// tmux resizes the nearest cell around the pane whose parent has that
/// direction. A pane inside an inner split of the same direction would thus
/// resize a cell of the inner split.
fn resize_target(cell: &LayoutCell, direction: SplitDirection) -> Option<PaneId> {
    match cell {
        LayoutCell::Pane { pane, .. } => Some(*pane),
        LayoutCell::Split {
            direction: cell_direction,
            children,
            ..
        } => {
            if *cell_direction == direction {
                return None;
            }
            children
                .iter()
                .find_map(|child| resize_target(child, direction))
        }
    }
}

fn render_divider_handle(dragged: DraggedDivider) -> Stateful<gpui::Div> {
    let direction = dragged.direction;
    // One pane can be the target of two borders: the one after its cell and,
    // as a fallback, the one before it.
    let id = dragged.target.0 as usize * 2 + usize::from(dragged.grows_with_pointer);
    let handle = div()
        .id(match direction {
            SplitDirection::LeftRight => ("tmux-divider-columns", id),
            SplitDirection::TopBottom => ("tmux-divider-rows", id),
        })
        .absolute()
        .occlude()
        .on_drag(dragged, |dragged, _, _, cx| {
            cx.stop_propagation();
            cx.new(|_| dragged.clone())
        });
    match direction {
        SplitDirection::LeftRight => handle
            .top_0()
            .bottom_0()
            .left(-DIVIDER_HANDLE_SIZE / 2.)
            .w(DIVIDER_HANDLE_SIZE)
            .cursor_col_resize(),
        SplitDirection::TopBottom => handle
            .left_0()
            .right_0()
            .top(-DIVIDER_HANDLE_SIZE / 2.)
            .h(DIVIDER_HANDLE_SIZE)
            .cursor_row_resize(),
    }
}

#[derive(Clone, Copy)]
struct CellMetrics {
    cell_width: Pixels,
    line_height: Pixels,
    /// `None` when the panes show no header.
    header_height: Option<Pixels>,
}

impl CellMetrics {
    /// A window with one pane shows no pane header. The full layout decides
    /// and not the visible one: a zoomed pane keeps its header, so that a
    /// zoom does not change the client size.
    fn for_window(self, window: &TmuxWindow) -> Self {
        let has_split = matches!(window.layout.root, Some(LayoutCell::Split { .. }));
        Self {
            header_height: self.header_height.filter(|_| has_split),
            ..self
        }
    }
}

pub(crate) struct TmuxView {
    session: Entity<TmuxSession>,
    gateway: Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    focus_handle: FocusHandle,
    panes: HashMap<PaneId, PaneView>,
    /// A pane that the user selected in Zed and that tmux did not confirm yet.
    /// Until then, the active pane that tmux reports is not followed, so that
    /// two fast clicks do not move the focus back and forth.
    pending_active_pane: Option<PaneId>,
    last_active_pane: Option<PaneId>,
    /// The focus handle of the terminal tab. The tab has no key handlers in
    /// control mode, so focus there must go on to a pane.
    gateway_focus_handle: FocusHandle,
    prompt: Option<Prompt>,
    pane_drop_target: Option<(PaneId, DropZone)>,
    divider_drag: Option<DividerDrag>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TmuxViewEvent> for TmuxView {}

impl Focusable for TmuxView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TmuxView {
    pub(crate) fn new(
        session: Entity<TmuxSession>,
        gateway: Entity<Terminal>,
        gateway_focus_handle: FocusHandle,
        workspace: WeakEntity<Workspace>,
        project: WeakEntity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe_in(&session, window, Self::handle_session_event);
        let mut this = Self {
            session,
            gateway,
            workspace,
            project,
            focus_handle: cx.focus_handle(),
            panes: HashMap::default(),
            pending_active_pane: None,
            last_active_pane: None,
            gateway_focus_handle,
            prompt: None,
            pane_drop_target: None,
            divider_drag: None,
            _subscriptions: vec![subscription],
        };
        this.sync_panes(window, cx);
        this
    }

    pub(crate) fn is_attached(&self, cx: &App) -> bool {
        self.session.read(cx).is_attached()
    }

    pub(crate) fn title(&self, cx: &App) -> String {
        self.session.read(cx).name().to_string()
    }

    pub(crate) fn active_pane_terminal(&self, cx: &App) -> Option<Entity<Terminal>> {
        let pane = self.active_pane(cx)?;
        Some(self.panes.get(&pane)?.terminal.clone())
    }

    pub(crate) fn focus_active_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prompt) = &self.prompt {
            window.focus(&prompt.editor.focus_handle(cx), cx);
            return;
        }
        // Without a pane view the focus stays where it is, and `sync_focus`
        // moves it when the pane view exists.
        if let Some(pane) = self.active_pane(cx).and_then(|pane| self.panes.get(&pane)) {
            window.focus(&pane.view.focus_handle(cx), cx);
        }
    }

    fn visible_panes(&self, cx: &App) -> Vec<PaneId> {
        self.session
            .read(cx)
            .active_window()
            .map(|window| {
                window
                    .visible_layout
                    .panes()
                    .into_iter()
                    .map(|(pane, _)| pane)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tmux_active_pane(&self, cx: &App) -> Option<PaneId> {
        let visible = self.visible_panes(cx);
        self.session
            .read(cx)
            .active_window()
            .and_then(|window| window.active_pane)
            .filter(|pane| visible.contains(pane))
            .or_else(|| visible.first().copied())
    }

    /// The pane that gets the keys and that the search of the tab uses.
    fn active_pane(&self, cx: &App) -> Option<PaneId> {
        self.pending_active_pane
            .filter(|pane| self.visible_panes(cx).contains(pane))
            .or_else(|| self.tmux_active_pane(cx))
    }

    fn handle_session_event(
        &mut self,
        _session: &Entity<TmuxSession>,
        event: &TmuxSessionEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TmuxSessionEvent::Changed => {
                self.sync_panes(window, cx);
                self.sync_focus(window, cx);
                cx.emit(TmuxViewEvent::TitleChanged);
                cx.notify();
            }
            TmuxSessionEvent::Message(message) => {
                struct TmuxMessage;
                let message = message.clone();
                self.workspace
                    .update(cx, |workspace, cx| {
                        workspace.show_toast(
                            Toast::new(NotificationId::unique::<TmuxMessage>(), message),
                            cx,
                        );
                    })
                    .ok();
            }
        }
    }

    fn sync_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let terminals: Vec<(PaneId, Entity<Terminal>)> = session
            .windows()
            .iter()
            .flat_map(|window| window.layout.panes())
            .filter_map(|(pane, _)| Some((pane, session.pane_terminal(pane)?.clone())))
            .collect();

        let current: HashSet<PaneId> = terminals.iter().map(|(pane, _)| *pane).collect();
        self.panes.retain(|pane, _| current.contains(pane));

        for (pane, terminal) in terminals {
            if self
                .panes
                .get(&pane)
                .is_some_and(|existing| existing.terminal == terminal)
            {
                continue;
            }
            let view = cx.new(|cx| {
                let mut view = TerminalView::new(
                    terminal.clone(),
                    self.workspace.clone(),
                    None,
                    self.project.clone(),
                    window,
                    cx,
                );
                view.set_tmux_pane(cx);
                view
            });
            let subscriptions = vec![
                cx.on_focus_in(&view.focus_handle(cx), window, move |this, window, cx| {
                    this.pane_focused(pane, window, cx);
                }),
                cx.subscribe(
                    &terminal,
                    move |this, _, event: &TerminalEvent, cx| match event {
                        TerminalEvent::Wakeup => {
                            if this.active_pane(cx) == Some(pane) {
                                cx.emit(TmuxViewEvent::ActivePaneWakeup);
                            }
                        }
                        TerminalEvent::TitleChanged => cx.notify(),
                        _ => {}
                    },
                ),
            ];
            self.panes.insert(
                pane,
                PaneView {
                    view,
                    terminal,
                    _subscriptions: subscriptions,
                },
            );
        }
    }

    /// Moves the Zed focus to the pane that tmux made active. The reverse
    /// direction is in `pane_clicked`. Neither sends a command as a reaction
    /// to tmux, so the two cannot loop.
    fn sync_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tmux_active = self.tmux_active_pane(cx);
        if let Some(pending) = self.pending_active_pane {
            let confirmed = tmux_active == Some(pending);
            if confirmed || !self.visible_panes(cx).contains(&pending) {
                self.pending_active_pane = None;
            } else {
                return;
            }
        }
        self.report_active_pane(cx);

        if self.prompt.is_some() {
            return;
        }
        // `contains_focused` uses the last rendered frame. When tmux changes
        // the window two times before a render, the focus is in a pane that
        // the frame does not have.
        let has_focus = self.gateway_focus_handle.is_focused(window)
            || self.focus_handle.contains_focused(window, cx)
            || self
                .panes
                .values()
                .any(|pane| pane.view.focus_handle(cx).is_focused(window));
        if has_focus && let Some(pane) = tmux_active.and_then(|pane| self.panes.get(&pane)) {
            let focus_handle = pane.view.focus_handle(cx);
            if !focus_handle.is_focused(window) {
                window.focus(&focus_handle, cx);
            }
        }
    }

    /// Selects a pane in tmux when the user clicks it.
    fn pane_clicked(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        if self.active_pane(cx) != Some(pane) {
            self.pending_active_pane = Some(pane);
            self.send(TmuxCommand::SelectPane(pane), cx);
            self.report_active_pane(cx);
        }
    }

    /// A click selects its pane before the focus arrives. Focus in a
    /// different pane thus comes from the workspace, which gives the focus
    /// back to the view that had it last. That pane can be inactive or in a
    /// hidden tmux window, so the focus goes on to the active pane.
    fn pane_focused(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_pane(cx) != Some(pane) {
            self.focus_active_pane(window, cx);
        }
    }

    fn report_active_pane(&mut self, cx: &mut Context<Self>) {
        let active = self.active_pane(cx);
        if active == self.last_active_pane {
            return;
        }
        // The search of the tab moves to the new pane, so the old pane must
        // not keep its highlights.
        if let Some(previous) = self.last_active_pane.and_then(|pane| self.panes.get(&pane)) {
            previous
                .terminal
                .update(cx, |terminal, _| terminal.matches.clear());
        }
        self.last_active_pane = active;
        cx.emit(TmuxViewEvent::ActivePaneChanged);
        cx.notify();
    }

    fn send(&self, command: TmuxCommand, cx: &App) {
        self.session.read(cx).send(command);
    }

    fn select_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane_view) = self.panes.get(&pane) {
            window.focus(&pane_view.view.focus_handle(cx), cx);
        }
    }

    fn move_pane_to_window(&self, pane: PaneId, window: WindowId, cx: &App) {
        let already_there = self
            .session
            .read(cx)
            .window(window)
            .is_some_and(|window| window.layout.panes().iter().any(|(id, _)| *id == pane));
        if !already_there {
            self.send(
                TmuxCommand::MovePaneToWindow {
                    source: pane,
                    target: window,
                },
                cx,
            );
        }
    }

    fn pane_drag_moved(
        &mut self,
        pane: PaneId,
        event: &DragMoveEvent<DraggedTmuxPane>,
        cx: &mut Context<Self>,
    ) {
        // Each pane gets this event for each pointer move, also when the
        // pointer is over a different pane.
        let position = event.event.position;
        let target = (event.drag(cx).pane != pane && event.bounds.contains(&position))
            .then(|| (pane, DropZone::at(event.bounds, position)));
        let is_current = self
            .pane_drop_target
            .is_some_and(|(current, _)| current == pane);
        if target.is_some() || is_current {
            if self.pane_drop_target != target {
                self.pane_drop_target = target;
                cx.notify();
            }
        }
    }

    fn pane_dropped(&mut self, source: PaneId, target: PaneId, cx: &mut Context<Self>) {
        let zone = self
            .pane_drop_target
            .take()
            .filter(|(pane, _)| *pane == target)
            .map_or(DropZone::Center, |(_, zone)| zone);
        cx.notify();
        if source == target {
            return;
        }
        let join = |direction, before| TmuxCommand::JoinPane {
            source,
            target,
            direction,
            before,
        };
        self.send(
            match zone {
                DropZone::Center => TmuxCommand::SwapPanes { source, target },
                DropZone::Left => join(SplitDirection::LeftRight, true),
                DropZone::Right => join(SplitDirection::LeftRight, false),
                DropZone::Top => join(SplitDirection::TopBottom, true),
                DropZone::Bottom => join(SplitDirection::TopBottom, false),
            },
            cx,
        );
    }

    fn divider_dragged(
        &mut self,
        event: &DragMoveEvent<DraggedDivider>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(metrics) = self.cell_metrics(cx) else {
            return;
        };
        let dragged = event.drag(cx).clone();
        let (position, unit) = match dragged.direction {
            SplitDirection::LeftRight => (event.event.position.x, metrics.cell_width),
            SplitDirection::TopBottom => (event.event.position.y, metrics.line_height),
        };
        if unit <= px(0.) {
            return;
        }
        let drag = self.divider_drag.get_or_insert(DividerDrag {
            start_position: position,
            last_size: dragged.start_size,
        });
        let moved_cells = ((position - drag.start_position) / unit).round() as i64;
        let moved_cells = if dragged.grows_with_pointer {
            moved_cells
        } else {
            -moved_cells
        };
        let size = (i64::from(dragged.start_size) + moved_cells)
            .clamp(1, i64::from(dragged.max_size)) as u32;
        if size == drag.last_size {
            return;
        }
        drag.last_size = size;
        // tmux answers with a layout change, and the view then draws the new sizes.
        let (columns, rows) = match dragged.direction {
            SplitDirection::LeftRight => (Some(size), None),
            SplitDirection::TopBottom => (None, Some(size)),
        };
        self.send(
            TmuxCommand::ResizePaneTo {
                target: dragged.target,
                columns,
                rows,
            },
            cx,
        );
    }

    fn open_prompt(
        &mut self,
        kind: PromptKind,
        initial_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| Editor::single_line(window, cx));
        let subscription = cx.subscribe_in(&editor, window, {
            let editor = editor.clone();
            move |_, _, event: &EditorEvent, window, cx| {
                if let EditorEvent::Blurred = event {
                    // Deferred, so that the focus is settled before the check.
                    let editor = editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let is_current = this
                            .prompt
                            .as_ref()
                            .is_some_and(|prompt| prompt.editor == editor);
                        if is_current && !editor.focus_handle(cx).is_focused(window) {
                            this.prompt = None;
                            cx.notify();
                        }
                    });
                }
            }
        });
        editor.update(cx, |editor, cx| {
            editor.set_text(initial_text, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        self.prompt = Some(Prompt {
            kind,
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn confirm_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        let text = prompt.editor.read(cx).text(cx);
        match prompt.kind {
            PromptKind::RenameWindow(window_id) => {
                if !text.trim().is_empty() {
                    self.send(
                        TmuxCommand::RenameWindow {
                            target: Some(window_id),
                            name: text,
                        },
                        cx,
                    );
                }
            }
            PromptKind::RenameSession => {
                if !text.trim().is_empty() {
                    self.send(TmuxCommand::RenameSession { name: text }, cx);
                }
            }
            PromptKind::Command => self.session.read(cx).run_command_line(&text),
        }
        self.focus_active_pane(window, cx);
        cx.notify();
    }

    fn dismiss_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompt.take().is_some() {
            self.focus_active_pane(window, cx);
            cx.notify();
        }
    }

    fn rename_window(&mut self, _: &RenameWindow, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, name)) = self
            .session
            .read(cx)
            .active_window()
            .map(|window| (window.id, window.name.clone()))
        else {
            return;
        };
        self.open_prompt(PromptKind::RenameWindow(id), name, window, cx);
    }

    fn rename_session(&mut self, _: &RenameSession, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.session.read(cx).name().to_string();
        self.open_prompt(PromptKind::RenameSession, name, window, cx);
    }

    fn command_prompt(&mut self, _: &CommandPrompt, window: &mut Window, cx: &mut Context<Self>) {
        self.open_prompt(PromptKind::Command, String::new(), window, cx);
    }

    fn resync(&mut self, _: &Resync, window: &mut Window, cx: &mut Context<Self>) {
        // A selection that tmux does not confirm stops `sync_focus`, so the
        // view follows tmux again only without it.
        self.pending_active_pane = None;
        self.session.read(cx).resync();
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn force_quit(&mut self, _: &ForceQuit, _: &mut Window, cx: &mut Context<Self>) {
        self.gateway.update(cx, |terminal, cx| {
            terminal.force_end_tmux_control_mode(cx);
        });
    }

    /// The cell size that the terminal element of a pane uses. The element
    /// stores it in the terminal at each paint, so this view needs no second
    /// font calculation that could disagree with the element.
    fn cell_metrics(&self, cx: &App) -> Option<CellMetrics> {
        let terminal = self
            .active_pane_terminal(cx)
            .or_else(|| Some(self.panes.values().next()?.terminal.clone()))?;
        let bounds = terminal.read(cx).last_content().terminal_bounds;
        Some(CellMetrics {
            cell_width: bounds.cell_width,
            line_height: bounds.line_height,
            header_height: Some(Tab::container_height(cx)),
        })
    }

    /// Gives tmux the largest client size, in cells, that fits into the area for the panes.
    fn update_client_size(&mut self, area: Size<Pixels>, cx: &mut Context<Self>) {
        let Some(metrics) = self.cell_metrics(cx) else {
            return;
        };
        if metrics.cell_width <= px(0.) || metrics.line_height <= px(0.) {
            return;
        }
        // All windows of a session have one size, so the window that needs
        // the most pixels around its cells sets the size.
        let (overhead_width, overhead_height) = self
            .session
            .read(cx)
            .windows()
            .iter()
            // The full layout and not the visible one: a zoom would else
            // change the client size and resize all windows two times.
            .filter_map(|window| {
                let root = window.layout.root.as_ref()?;
                Some(layout_overhead(root, metrics.for_window(window)))
            })
            .fold(
                (metrics.cell_width + PANE_SLACK, PANE_SLACK),
                |(width, height), (other_width, other_height)| {
                    (width.max(other_width), height.max(other_height))
                },
            );
        let columns = ((area.width - overhead_width) / metrics.cell_width).floor();
        let rows = ((area.height - overhead_height) / metrics.line_height).floor();
        if columns < 1. || rows < 1. {
            return;
        }
        self.session.update(cx, |session, _| {
            session.set_client_size(columns as u32, rows as u32);
        });
    }

    fn render_window_tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        let windows = self.session.read(cx).windows();
        let active_index = windows.iter().position(|window| window.active);
        let last_index = windows.len().saturating_sub(1);
        let tabs = windows
            .iter()
            .enumerate()
            .map(|(index, window)| {
                let position = if index == 0 {
                    TabPosition::First
                } else if index == last_index {
                    TabPosition::Last
                } else {
                    TabPosition::Middle(index.cmp(&active_index.unwrap_or(0)))
                };
                self.render_window_tab(window, index, position, cx)
            })
            .collect::<Vec<_>>();

        TabBar::new("tmux-windows").children(tabs).end_child(
            div()
                .drag_over::<DraggedTmuxPane>(|style, _, _, cx| {
                    style.bg(cx.theme().colors().drop_target_background)
                })
                .on_drop(cx.listener(|this, dragged: &DraggedTmuxPane, _, cx| {
                    this.send(
                        TmuxCommand::BreakPane {
                            target: Some(dragged.pane),
                        },
                        cx,
                    );
                }))
                .child(
                    IconButton::new("tmux-new-window", IconName::Plus)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("New tmux Window"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(TmuxCommand::NewWindow, cx);
                        })),
                ),
        )
    }

    fn render_window_tab(
        &self,
        window: &TmuxWindow,
        index: usize,
        position: TabPosition,
        cx: &Context<Self>,
    ) -> Tab {
        let id = window.id;
        let is_active = window.active;
        let name = format!("{}:{}", window.index, window.name);
        Tab::new(("tmux-window", id.0 as usize))
            .position(position)
            .close_side(tab_close_side(cx))
            .toggle_state(is_active)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.send(TmuxCommand::SelectWindow(id), cx);
            }))
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.is_middle_click() {
                    this.send(TmuxCommand::KillWindow { target: Some(id) }, cx);
                    cx.stop_propagation();
                }
            }))
            .on_drag(
                DraggedTmuxWindow {
                    window: id,
                    index,
                    name: name.clone(),
                },
                |dragged, _, _, cx| cx.new(|_| dragged.clone()),
            )
            .drag_over::<DraggedTmuxWindow>(move |style, dragged, _, cx| {
                let style = style
                    .bg(cx.theme().colors().drop_target_background)
                    .border_color(cx.theme().colors().drop_target_border)
                    .border_0();
                match index.cmp(&dragged.index) {
                    Ordering::Less => style.border_l_2(),
                    Ordering::Greater => style.border_r_2(),
                    Ordering::Equal => style,
                }
            })
            .drag_over::<DraggedTmuxPane>(|style, _, _, cx| {
                style.bg(cx.theme().colors().drop_target_background)
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedTmuxWindow, _, cx| {
                    if dragged.window != id {
                        this.send(
                            TmuxCommand::MoveWindow {
                                source: dragged.window,
                                target: id,
                                before: index < dragged.index,
                            },
                            cx,
                        );
                    }
                }),
            )
            .on_drop(cx.listener(move |this, dragged: &DraggedTmuxPane, _, cx| {
                this.move_pane_to_window(dragged.pane, id, cx);
            }))
            .child(tab_label(name, is_active))
            .end_slot(close_button(
                "Close tmux Window",
                cx.listener(move |this, _, _, cx| {
                    this.send(TmuxCommand::KillWindow { target: Some(id) }, cx);
                }),
            ))
    }

    fn render_pane_header(
        &self,
        pane: PaneId,
        is_active: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let title = self
            .panes
            .get(&pane)
            .map(|pane| pane.terminal.read(cx).title(true))
            .unwrap_or_default();
        Tab::new(("tmux-pane", pane.0 as usize))
            .w_full()
            .close_side(tab_close_side(cx))
            .toggle_state(is_active)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_pane(pane, window, cx);
            }))
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.is_middle_click() {
                    this.send(TmuxCommand::KillPane { target: Some(pane) }, cx);
                    cx.stop_propagation();
                }
            }))
            .on_drag(
                DraggedTmuxPane {
                    pane,
                    title: title.clone(),
                },
                |dragged, _, _, cx| cx.new(|_| dragged.clone()),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .child(title_label(title, is_active)),
            )
            .end_slot(close_button(
                "Close tmux Pane",
                cx.listener(move |this, _, _, cx| {
                    this.send(TmuxCommand::KillPane { target: Some(pane) }, cx);
                }),
            ))
    }

    fn render_cell(
        &self,
        cell: &LayoutCell,
        metrics: CellMetrics,
        active_pane: Option<PaneId>,
        bordered_pane: Option<PaneId>,
        cx: &Context<Self>,
    ) -> AnyElement {
        match cell {
            LayoutCell::Pane { pane, geometry } => {
                let pane = *pane;
                // One cell more than the grid: the terminal element has a
                // gutter of one cell at its left. That gutter takes the place
                // of the separator column that tmux has between two panes.
                let width = metrics.cell_width * (geometry.width + 1) as f32 + PANE_SLACK;
                let grid_height = metrics.line_height * geometry.height as f32 + PANE_SLACK;
                let drop_zone = self
                    .pane_drop_target
                    .filter(|(target, _)| *target == pane)
                    .map(|(_, zone)| zone);
                let border_width = TerminalSettings::get_global(cx).tmux_active_pane_border_width;
                let border = (bordered_pane == Some(pane) && border_width > px(0.)).then(|| {
                    // A pane after the first column is under the divider of
                    // a split, which covers its first pixel column.
                    let divider_width = if geometry.x > 0 { px(1.) } else { px(0.) };
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .left(divider_width)
                        .border(border_width)
                        .border_color(cx.theme().colors().terminal_tmux_active_pane_border_color)
                });
                // The width is the smallest size of the pane. The pane grows
                // into the pixels that its part of the window has in addition
                // to the grid, so that the border covers them.
                v_flex()
                    .relative()
                    .flex_grow_1()
                    .flex_shrink_0()
                    .w(width)
                    .when(metrics.header_height.is_some(), |this| {
                        this.child(self.render_pane_header(pane, active_pane == Some(pane), cx))
                    })
                    .child(
                        div()
                            .relative()
                            .flex_grow_1()
                            .flex_shrink_0()
                            .w_full()
                            .child(
                                // The terminal element resizes the terminal
                                // to its bounds, so it gets the grid size and
                                // not the size of the pane.
                                div()
                                    .w(width)
                                    .h(grid_height)
                                    .children(self.panes.get(&pane).map(|pane| pane.view.clone())),
                            )
                            .children(border),
                    )
                    .child(
                        // Above the terminal, so that the terminal element
                        // cannot hide the pointer from these listeners.
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .on_any_mouse_down(cx.listener(move |this, _, _, cx| {
                                this.pane_clicked(pane, cx);
                            }))
                            .on_drag_move(cx.listener(
                                move |this, event: &DragMoveEvent<DraggedTmuxPane>, _, cx| {
                                    this.pane_drag_moved(pane, event, cx);
                                },
                            ))
                            .on_drop(cx.listener(move |this, dragged: &DraggedTmuxPane, _, cx| {
                                this.pane_dropped(dragged.pane, pane, cx);
                            }))
                            .children(drop_zone.map(|zone| {
                                let highlight = div()
                                    .absolute()
                                    .bg(cx.theme().colors().drop_target_background);
                                match zone {
                                    DropZone::Center => highlight.top_0().left_0().size_full(),
                                    DropZone::Left => highlight.top_0().left_0().h_full().w_1_2(),
                                    DropZone::Right => highlight.top_0().right_0().h_full().w_1_2(),
                                    DropZone::Top => highlight.top_0().left_0().w_full().h_1_2(),
                                    DropZone::Bottom => {
                                        highlight.bottom_0().left_0().w_full().h_1_2()
                                    }
                                }
                            })),
                    )
                    .into_any_element()
            }
            LayoutCell::Split {
                direction,
                children,
                ..
            } => {
                let direction = *direction;
                let border_color = cx.theme().colors().border;
                let container = match direction {
                    SplitDirection::LeftRight => h_flex(),
                    SplitDirection::TopBottom => v_flex(),
                };
                container
                    .flex_grow_1()
                    .flex_shrink_0()
                    .items_stretch()
                    .children(children.iter().enumerate().map(|(index, child)| {
                        let is_last = index + 1 == children.len();
                        let previous = index.checked_sub(1).and_then(|index| children.get(index));
                        let divider = previous.map(|_| {
                            // Not in the layout flow: a divider with a size of
                            // its own would move the panes off the cell grid.
                            let divider = div().absolute().top_0().left_0().bg(border_color);
                            match direction {
                                SplitDirection::LeftRight => divider.bottom_0().w_px(),
                                SplitDirection::TopBottom => divider.right_0().h_px(),
                            }
                        });
                        let handle = previous
                            .and_then(|previous| {
                                DraggedDivider::between(previous, child, is_last, direction)
                            })
                            .map(render_divider_handle);
                        // Only the last cell grows: the cells before it keep
                        // their grid size, so that they stay on the cell grid.
                        h_flex()
                            .relative()
                            .items_stretch()
                            .flex_none()
                            .when(is_last, |this| this.flex_grow_1())
                            .child(self.render_cell(child, metrics, active_pane, bordered_pane, cx))
                            .children(divider)
                            .children(handle)
                    }))
                    .into_any_element()
            }
        }
    }

    fn render_prompt(&self, prompt: &Prompt, cx: &Context<Self>) -> impl IntoElement {
        let label = match prompt.kind {
            PromptKind::RenameWindow(_) => "Rename window:",
            PromptKind::RenameSession => "Rename session:",
            PromptKind::Command => "tmux command:",
        };
        // Not in the layout flow: a prompt that takes height from the panes
        // would resize the tmux session each time it opens and closes.
        h_flex()
            .absolute()
            .bottom_0()
            .left_0()
            .w_full()
            .occlude()
            .gap_2()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().tab_bar_background)
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.confirm_prompt(window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                this.dismiss_prompt(window, cx);
            }))
            .child(Label::new(label).color(Color::Muted))
            .child(div().flex_1().child(prompt.editor.clone()))
    }
}

/// The pixels that a layout cell needs in addition to its terminal cells.
///
/// A pane needs a gutter at its left and, if the window shows pane headers, a
/// header above its grid. tmux puts one separator cell between two panes, and
/// Zed draws no separator cell, so each separator gives one cell back.
fn layout_overhead(cell: &LayoutCell, metrics: CellMetrics) -> (Pixels, Pixels) {
    match cell {
        LayoutCell::Pane { .. } => (
            metrics.cell_width + PANE_SLACK,
            metrics.header_height.unwrap_or_default() + PANE_SLACK,
        ),
        LayoutCell::Split {
            direction,
            children,
            ..
        } => {
            let separators = children.len().saturating_sub(1) as f32;
            let overheads = children
                .iter()
                .map(|child| layout_overhead(child, metrics))
                .collect::<Vec<_>>();
            let widths = overheads.iter().map(|(width, _)| *width);
            let heights = overheads.iter().map(|(_, height)| *height);
            match direction {
                SplitDirection::LeftRight => (
                    widths.fold(px(0.), |sum, width| sum + width) - metrics.cell_width * separators,
                    heights.fold(px(0.), Pixels::max),
                ),
                SplitDirection::TopBottom => (
                    widths.fold(px(0.), Pixels::max),
                    heights.fold(px(0.), |sum, height| sum + height)
                        - metrics.line_height * separators,
                ),
            }
        }
    }
}

fn tab_label(title: String, is_active: bool) -> gpui::Div {
    h_flex()
        .gap_1()
        .child(Icon::new(IconName::Terminal).color(Color::Muted))
        .child(title_label(title, is_active))
}

fn title_label(title: String, is_active: bool) -> Label {
    Label::new(title)
        .single_line()
        .truncate()
        .color(if is_active {
            Color::Default
        } else {
            Color::Muted
        })
}

fn tab_close_side(cx: &App) -> TabCloseSide {
    match ItemSettings::get_global(cx).close_position {
        ClosePosition::Left => TabCloseSide::Start,
        ClosePosition::Right => TabCloseSide::End,
    }
}

fn close_button(
    tooltip: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> IconButton {
    IconButton::new("close", IconName::Close)
        .visible_on_hover("")
        .shape(IconButtonShape::Square)
        .icon_color(Color::Muted)
        .size(ButtonSize::None)
        .icon_size(IconSize::Small)
        .tooltip(Tooltip::text(tooltip))
        .on_click(on_click)
}

impl Render for TmuxView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A drag can end outside of this view, which then gets no drop event.
        if !cx.has_active_drag() {
            self.pane_drop_target = None;
            self.divider_drag = None;
        }

        let metrics = self.cell_metrics(cx);
        let active_pane = self.active_pane(cx);
        let layout = self.session.read(cx).active_window().and_then(|window| {
            let metrics = metrics?.for_window(window);
            Some((window.visible_layout.root.clone()?, metrics))
        });
        let this = cx.entity().downgrade();

        // Like tmux, which draws pane borders only between panes.
        let bordered_pane =
            active_pane.filter(|_| matches!(layout, Some((LayoutCell::Split { .. }, _))));
        let panes = layout.map(|(layout, metrics)| {
            self.render_cell(&layout, metrics, active_pane, bordered_pane, cx)
        });
        let prompt = self
            .prompt
            .as_ref()
            .map(|prompt| self.render_prompt(prompt, cx).into_any_element());

        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &NewWindow, _, cx| {
                this.send(TmuxCommand::NewWindow, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitWindowHorizontally, _, cx| {
                this.send(
                    TmuxCommand::SplitWindow {
                        direction: SplitDirection::LeftRight,
                        target: None,
                    },
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &SplitWindowVertically, _, cx| {
                this.send(
                    TmuxCommand::SplitWindow {
                        direction: SplitDirection::TopBottom,
                        target: None,
                    },
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &KillPane, _, cx| {
                this.send(TmuxCommand::KillPane { target: None }, cx);
            }))
            .on_action(cx.listener(|this, _: &KillWindow, _, cx| {
                this.send(TmuxCommand::KillWindow { target: None }, cx);
            }))
            .on_action(cx.listener(|this, _: &NextWindow, _, cx| {
                this.send(TmuxCommand::NextWindow, cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousWindow, _, cx| {
                this.send(TmuxCommand::PreviousWindow, cx);
            }))
            .on_action(cx.listener(|this, _: &LastWindow, _, cx| {
                this.send(TmuxCommand::LastWindow, cx);
            }))
            .on_action(cx.listener(|this, action: &SelectWindow, _, cx| {
                this.send(TmuxCommand::SelectWindowIndex(action.index), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPaneLeft, _, cx| {
                this.send(TmuxCommand::SelectPaneInDirection(Direction::Left), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPaneRight, _, cx| {
                this.send(TmuxCommand::SelectPaneInDirection(Direction::Right), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPaneUp, _, cx| {
                this.send(TmuxCommand::SelectPaneInDirection(Direction::Up), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPaneDown, _, cx| {
                this.send(TmuxCommand::SelectPaneInDirection(Direction::Down), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNextPane, _, cx| {
                this.send(TmuxCommand::SelectNextPane, cx);
            }))
            .on_action(cx.listener(|this, _: &LastPane, _, cx| {
                this.send(TmuxCommand::LastPane, cx);
            }))
            .on_action(cx.listener(|this, _: &ResizePaneZoom, _, cx| {
                this.send(TmuxCommand::ResizePaneZoom { target: None }, cx);
            }))
            .on_action(cx.listener(|this, _: &ResizePaneLeft, _, cx| {
                this.send(resize_pane(Direction::Left), cx);
            }))
            .on_action(cx.listener(|this, _: &ResizePaneRight, _, cx| {
                this.send(resize_pane(Direction::Right), cx);
            }))
            .on_action(cx.listener(|this, _: &ResizePaneUp, _, cx| {
                this.send(resize_pane(Direction::Up), cx);
            }))
            .on_action(cx.listener(|this, _: &ResizePaneDown, _, cx| {
                this.send(resize_pane(Direction::Down), cx);
            }))
            .on_action(cx.listener(|this, _: &SwapPaneUp, _, cx| {
                this.send(TmuxCommand::SwapPaneWithPrevious, cx);
            }))
            .on_action(cx.listener(|this, _: &SwapPaneDown, _, cx| {
                this.send(TmuxCommand::SwapPaneWithNext, cx);
            }))
            .on_action(cx.listener(|this, _: &BreakPane, _, cx| {
                this.send(TmuxCommand::BreakPane { target: None }, cx);
            }))
            .on_action(cx.listener(|this, _: &NextLayout, _, cx| {
                this.send(TmuxCommand::NextLayout, cx);
            }))
            .on_action(cx.listener(|this, _: &RotateWindow, _, cx| {
                this.send(TmuxCommand::RotateWindow, cx);
            }))
            .on_action(cx.listener(|this, _: &DetachClient, _, cx| {
                this.session.read(cx).detach();
            }))
            .on_action(cx.listener(Self::rename_window))
            .on_action(cx.listener(Self::rename_session))
            .on_action(cx.listener(Self::command_prompt))
            .on_action(cx.listener(Self::resync))
            .on_action(cx.listener(Self::force_quit))
            .child(self.render_window_tabs(cx))
            .child(
                h_flex()
                    .relative()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .bg(cx.theme().colors().terminal_background)
                    .on_drag_move(cx.listener(Self::divider_dragged))
                    .on_drop(cx.listener(|this, _: &DraggedDivider, _, cx| {
                        this.divider_drag = None;
                        cx.notify();
                    }))
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.update_client_size(bounds.size, cx);
                                })
                                .ok();
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .children(panes)
                    .children(prompt),
            )
    }
}

fn resize_pane(direction: Direction) -> TmuxCommand {
    TmuxCommand::ResizePaneBy {
        direction,
        cells: 1,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use settings::SettingsStore;
    use terminal::{
        TerminalBuilder,
        terminal_settings::{AlternateScroll, CursorShape},
    };
    use util::paths::PathStyle;

    use super::*;
    use crate::tests::init_test_with_window;

    /// Plays the tmux side of a session on a real PTY. It writes each command
    /// for a user action back as output of pane 0, so a test can see it.
    const SCRIPTED_TMUX: &str = r#"
stty raw -echo
one='{"V":2,"L":{"t":"p","w":40,"h":6,"x":0,"y":0,"a":true,"i":0,"I":"%0"}}'
two='{"V":2,"L":{"t":"h","w":40,"h":6,"x":0,"y":0,"c":[{"t":"p","w":20,"h":6,"x":0,"y":0,"i":0,"I":"%0"},{"t":"p","w":19,"h":6,"x":21,"y":0,"a":true,"i":1,"I":"%1"}]}}'
layout=$one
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
show() {
    printf '%%output %%0 cmd:%s\\015\\012\r\n' "$1"
}
printf '\033P1000p%%begin 1 1 0\r\n%%end 1 1 0\r\n%%session-changed $0 main\r\n'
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
            reply "zsh" ;;
        "display-message -p -t"*)
            reply "0 1 0 5 0 0 0 1 0 0 0 1 0 0 0 0 0 0 0 20 6 0 8,16" ;;
        "capture-pane -p -e -N"*|"capture-pane -p -e -J -t %"[0-9])
            reply "restored" "" "" "" "" "" ;;
        capture-pane*)
            reply "" ;;
        "split-window -h")
            reply
            layout=$two
            printf '%%window-pane-changed @0 %%1\r\n%%layout-change @0 %s %s *\r\n' "$two" "$two"
            show "$line" ;;
        "select-pane -t %0")
            reply
            printf '%%window-pane-changed @0 %%0\r\n'
            show "$line" ;;
        detach-client)
            reply
            printf '%%exit\r\n'
            IFS= read -r empty
            printf '\033\\detached\r\n'
            break ;;
        refresh-client*)
            reply ;;
        *)
            reply
            show "$line" ;;
    esac
done
sleep 2
"#;

    async fn wait_until(
        cx: &mut VisualTestContext,
        what: &str,
        mut condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            if condition(cx) {
                return;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        panic!("timed out waiting for {what}");
    }

    fn pane_content(tmux_view: &Entity<TmuxView>, pane: u32, cx: &mut VisualTestContext) -> String {
        tmux_view.read_with(cx, |tmux_view, cx| {
            tmux_view
                .panes
                .get(&PaneId(pane))
                .map(|pane| pane.terminal.read(cx).get_content().replace('\n', ""))
                .unwrap_or_default()
        })
    }

    #[test]
    fn divider_drag_targets_a_pane_that_moves_the_dragged_border() {
        use terminal::tmux::CellGeometry;

        let pane = |id, x, width| LayoutCell::Pane {
            pane: PaneId(id),
            geometry: CellGeometry {
                x,
                y: 0,
                width,
                height: 10,
            },
        };
        let split = |direction, x, width, children| LayoutCell::Split {
            direction,
            geometry: CellGeometry {
                x,
                y: 0,
                width,
                height: 10,
            },
            children,
        };
        let columns = SplitDirection::LeftRight;
        let rows = SplitDirection::TopBottom;

        let dragged =
            DraggedDivider::between(&pane(1, 0, 20), &pane(2, 21, 30), false, columns).unwrap();
        assert_eq!(dragged.target, PaneId(1));
        assert!(dragged.grows_with_pointer);
        assert_eq!((dragged.start_size, dragged.max_size), (20, 49));

        // In a stack of panes, each pane resizes the whole stack in the split around it.
        let stack = split(rows, 0, 20, vec![pane(1, 0, 20), pane(2, 0, 20)]);
        let dragged = DraggedDivider::between(&stack, &pane(3, 21, 30), false, columns).unwrap();
        assert_eq!(dragged.target, PaneId(1));

        // A pane in an inner split of the same direction resizes only that
        // inner split, so a grid has no pane for the border after it.
        let grid = split(
            rows,
            0,
            41,
            vec![
                split(columns, 0, 41, vec![pane(1, 0, 20), pane(2, 21, 20)]),
                split(columns, 0, 41, vec![pane(3, 0, 20), pane(4, 21, 20)]),
            ],
        );
        assert!(DraggedDivider::between(&grid, &pane(5, 42, 30), false, columns).is_none());
        let dragged = DraggedDivider::between(&grid, &pane(5, 42, 30), true, columns).unwrap();
        assert_eq!(dragged.target, PaneId(5));
        assert!(!dragged.grows_with_pointer);
        assert_eq!(dragged.start_size, 30);
    }

    /// Opens a terminal tab that runs the scripted tmux, and waits for the tmux view.
    async fn open_scripted_tmux(
        cx: &mut TestAppContext,
    ) -> (
        Entity<TerminalView>,
        Entity<TmuxView>,
        Entity<Workspace>,
        VisualTestContext,
    ) {
        cx.executor().allow_parking();
        let (project, workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| {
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
                    terminal::TerminalMode::interactive(),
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
        let terminal_view = window_handle
            .update(cx, |_, window, cx| {
                let terminal = cx.new(|cx| builder.subscribe(cx));
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal,
                        workspace.downgrade(),
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    )
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(
                            Box::new(terminal_view.clone()),
                            true,
                            true,
                            None,
                            window,
                            cx,
                        );
                    });
                });
                terminal_view
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        wait_until(&mut cx, "the tmux view with its first pane", |cx| {
            terminal_view.read_with(cx, |terminal_view, cx| {
                terminal_view
                    .attached_tmux_view(cx)
                    .is_some_and(|tmux_view| tmux_view.read(cx).panes.contains_key(&PaneId(0)))
            })
        })
        .await;
        let tmux_view = terminal_view.read_with(&cx, |terminal_view, cx| {
            terminal_view.attached_tmux_view(cx).unwrap()
        });
        (terminal_view, tmux_view, workspace, cx)
    }

    #[gpui::test]
    async fn test_closing_the_tab_detaches_from_tmux(cx: &mut TestAppContext) {
        let (terminal_view, tmux_view, workspace, mut cx) = open_scripted_tmux(cx).await;
        let cx = &mut cx;
        // Kept only to read the output of the scripted tmux after the views are gone.
        let terminal =
            terminal_view.read_with(cx, |terminal_view, _| terminal_view.terminal().clone());
        let item_id = terminal_view.entity_id();
        drop(terminal_view);
        drop(tmux_view);

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.close_item_by_id(item_id, workspace::SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();

        // The scripted tmux writes this only after `detach-client` and the empty line.
        wait_until(cx, "the exit of the scripted tmux", |cx| {
            terminal
                .read_with(cx, |terminal, _| terminal.get_content())
                .contains("detached")
        })
        .await;
    }

    #[gpui::test]
    async fn test_tmux_view_with_a_scripted_tmux(cx: &mut TestAppContext) {
        let (terminal_view, tmux_view, _workspace, mut cx) = open_scripted_tmux(cx).await;
        let cx = &mut cx;
        assert_eq!(
            tmux_view.read_with(cx, |tmux_view, cx| tmux_view.title(cx)),
            "main"
        );

        // The focus of the tab goes to the pane, and the pane has the `Tmux` context.
        wait_until(cx, "the focus in the first pane", |cx| {
            let pane_focus = tmux_view.read_with(cx, |tmux_view, cx| {
                tmux_view.panes[&PaneId(0)].view.focus_handle(cx)
            });
            cx.update(|window, _| pane_focus.is_focused(window))
        })
        .await;
        let contexts = cx.update(|window, _| window.context_stack());
        assert!(
            contexts
                .iter()
                .any(|context| context.contains("Terminal") && context.contains("Tmux")),
            "{contexts:?}"
        );
        wait_until(cx, "the restored content of the first pane", |cx| {
            pane_content(&tmux_view, 0, cx).contains("restored")
        })
        .await;

        // A window with one pane shows no pane header.
        assert!(cx.debug_bounds("TAB-tmux-window-0").is_some());
        assert!(cx.debug_bounds("TAB-tmux-pane-0").is_none());

        // Keys go to the pane as `send-keys`, and never to the PTY as text.
        cx.simulate_keystrokes("a");
        wait_until(cx, "the key of the pane", |cx| {
            pane_content(&tmux_view, 0, cx).contains("cmd:send-keys -H -t %0 61")
        })
        .await;

        // The search of the tab uses the terminal of the active pane.
        let search_terminal =
            terminal_view.read_with(cx, |terminal_view, cx| terminal_view.search_terminal(cx));
        assert_eq!(
            search_terminal.read_with(cx, |terminal, _| terminal.tmux_pane()),
            Some(PaneId(0))
        );

        // An action sends a tmux command, and the view follows the layout that tmux sends back.
        cx.dispatch_action(SplitWindowHorizontally);
        wait_until(cx, "the second pane with the focus", |cx| {
            let Some(pane_focus) = tmux_view.read_with(cx, |tmux_view, cx| {
                Some(tmux_view.panes.get(&PaneId(1))?.view.focus_handle(cx))
            }) else {
                return false;
            };
            cx.update(|window, _| pane_focus.is_focused(window))
        })
        .await;
        assert!(pane_content(&tmux_view, 0, cx).contains("cmd:split-window -h"));

        let cell_width = tmux_view.read_with(cx, |tmux_view, cx| {
            tmux_view.cell_metrics(cx).unwrap().cell_width
        });
        assert!(cell_width > px(0.));
        let window_tab = cx.debug_bounds("TAB-tmux-window-0").unwrap();
        let first_header = cx.debug_bounds("TAB-tmux-pane-0").unwrap();
        let second_header = cx.debug_bounds("TAB-tmux-pane-1").unwrap();
        // A header has the width of its pane: the columns of the pane and the
        // gutter. The layout engine rounds to device pixels.
        let close_to = |actual: Pixels, expected: Pixels| (actual - expected).abs() < px(1.);
        assert!(
            close_to(first_header.size.width, cell_width * 21. + PANE_SLACK),
            "{first_header:?}"
        );
        assert!(
            close_to(second_header.size.width, cell_width * 20. + PANE_SLACK),
            "{second_header:?}"
        );
        assert!(close_to(second_header.left(), first_header.right()));
        assert_eq!(first_header.top(), second_header.top());
        assert!(first_header.top() >= window_tab.bottom());

        // Focus that does not come from a click, such as the focus that the
        // workspace gives back to a view, goes on to the active pane and
        // selects no pane in tmux.
        let (first_focus, second_focus) = tmux_view.read_with(cx, |tmux_view, cx| {
            (
                tmux_view.panes[&PaneId(0)].view.focus_handle(cx),
                tmux_view.panes[&PaneId(1)].view.focus_handle(cx),
            )
        });
        cx.update(|window, cx| window.focus(&first_focus, cx));
        wait_until(cx, "the focus back in the active pane", |cx| {
            cx.update(|window, _| second_focus.is_focused(window))
        })
        .await;
        assert!(!pane_content(&tmux_view, 0, cx).contains("cmd:select-pane"));

        // A click on a pane header selects that pane in tmux.
        cx.simulate_click(first_header.center(), gpui::Modifiers::none());
        wait_until(cx, "the selection of the first pane", |cx| {
            pane_content(&tmux_view, 0, cx).contains("cmd:select-pane -t %0")
        })
        .await;

        // A drag of the border between the panes resizes the pane before the border.
        let no_modifiers = gpui::Modifiers::none();
        let border = gpui::point(second_header.left(), second_header.bottom() + px(20.));
        cx.simulate_mouse_down(border, gpui::MouseButton::Left, no_modifiers);
        for offset in [px(4.), px(5.), px(5.) + cell_width * 3.] {
            cx.simulate_mouse_move(
                gpui::point(border.x + offset, border.y),
                gpui::MouseButton::Left,
                no_modifiers,
            );
        }
        cx.simulate_mouse_up(
            gpui::point(border.x + px(5.) + cell_width * 3., border.y),
            gpui::MouseButton::Left,
            no_modifiers,
        );
        wait_until(cx, "the resize of the first pane", |cx| {
            pane_content(&tmux_view, 0, cx).contains("cmd:resize-pane -t %0 -x 23")
        })
        .await;

        // A pane header that is dropped on the left part of a pane moves its pane there.
        let source = second_header.center();
        let target = gpui::point(
            first_header.left() + px(10.),
            first_header.bottom() + px(30.),
        );
        cx.simulate_mouse_down(source, gpui::MouseButton::Left, no_modifiers);
        for position in [gpui::point(source.x - px(5.), source.y), target, target] {
            cx.simulate_mouse_move(position, gpui::MouseButton::Left, no_modifiers);
        }
        assert_eq!(
            tmux_view.read_with(cx, |tmux_view, _| tmux_view.pane_drop_target),
            Some((PaneId(0), DropZone::Left))
        );
        cx.simulate_mouse_up(target, gpui::MouseButton::Left, no_modifiers);
        wait_until(cx, "the move of the second pane", |cx| {
            pane_content(&tmux_view, 0, cx).contains("cmd:join-pane -h -b -s %1 -t %0")
        })
        .await;
        assert_eq!(
            tmux_view.read_with(cx, |tmux_view, _| tmux_view.pane_drop_target),
            None
        );

        // Zed has the first pane as active, but the window list of the
        // scripted tmux has the second pane. A selection that tmux does not
        // confirm stops the view from following tmux until the resync.
        cx.update(|window, cx| window.focus(&first_focus, cx));
        tmux_view.update(cx, |tmux_view, _| {
            tmux_view.pending_active_pane = Some(PaneId(0));
        });
        cx.dispatch_action(Resync);
        wait_until(cx, "the focus in the pane that tmux has as active", |cx| {
            cx.update(|window, _| second_focus.is_focused(window))
        })
        .await;
        assert!(pane_content(&tmux_view, 0, cx).contains("cmd:select-window"));
        assert_eq!(
            tmux_view.read_with(cx, |tmux_view, _| tmux_view.pending_active_pane),
            None
        );

        cx.dispatch_action(DetachClient);
        wait_until(cx, "the end of control mode", |cx| {
            terminal_view.read_with(cx, |terminal_view, _| terminal_view.tmux_view.is_none())
        })
        .await;
        let gateway_focus =
            terminal_view.read_with(cx, |terminal_view, cx| terminal_view.focus_handle(cx));
        assert!(cx.update(|window, _| gateway_focus.is_focused(window)));
        wait_until(cx, "the shell output after control mode", |cx| {
            terminal_view
                .read_with(cx, |terminal_view, cx| {
                    terminal_view.terminal().read(cx).get_content()
                })
                .contains("detached")
        })
        .await;
    }
}
