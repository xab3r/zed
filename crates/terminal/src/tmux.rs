//! Protocol core for tmux control mode (`tmux -CC`).
//!
//! Nothing in this module does I/O. The PTY reader thread feeds bytes to
//! [`ControlModeFilter`], which removes the control stream from the terminal
//! output. The gateway in `tmux_session.rs` turns the resulting events into
//! session state and pane output.

use std::{borrow::Cow, fmt};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

pub const MINIMUM_VERSION: TmuxVersion = TmuxVersion { major: 3, minor: 8 };

const START_SEQUENCE: &[u8] = b"\x1bP1000p";
const STRING_TERMINATOR: &[u8] = b"\x1b\\";
const ESCAPE: u8 = 0x1b;

/// A reply to `capture-pane -J` can hold a long wrapped line, so the limit is
/// generous. Its purpose is to bound memory when a program fakes the start
/// sequence and then never sends a line end.
const MAX_LINE_LENGTH: usize = 16 * 1024 * 1024;

const SEND_KEYS_CHUNK_SIZE: usize = 256;

pub const PANE_INFO_SUBSCRIPTION: &str = "zed-pane";

/// tmux stops the output of a pane when this client is so many seconds behind,
/// and sends `%pause`. Without this limit, tmux keeps all output of a fast
/// program in memory until Zed has read it.
pub const PAUSE_AFTER_SECONDS: u32 = 5;

macro_rules! tmux_id {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub u32);

        impl $name {
            pub fn parse(text: &str) -> Option<Self> {
                let digits = text.strip_prefix($prefix)?;
                if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                digits.parse().ok().map(Self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "{}{}", $prefix, self.0)
            }
        }
    };
}

tmux_id!(PaneId, '%');
tmux_id!(WindowId, '@');
tmux_id!(SessionId, '$');

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TmuxVersion {
    pub major: u32,
    pub minor: u32,
}

impl TmuxVersion {
    /// Reads `3.8`, `3.8a`, and `next-3.9`. Other forms give `None`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix("next-").unwrap_or(text);
        let (major, rest) = split_leading_number(text)?;
        let rest = rest.strip_prefix('.')?;
        let (minor, _) = split_leading_number(rest)?;
        Some(Self { major, minor })
    }
}

impl fmt::Display for TmuxVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

fn split_leading_number(text: &str) -> Option<(u32, &str)> {
    let end = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, rest) = text.split_at(end);
    Some((digits.parse().ok()?, rest))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// tmux sent `%exit`.
    Exit,
    /// The stream cannot be a tmux control stream, for example a line without an end.
    BrokenStream,
    /// The user left control mode with `tmux::ForceQuit`.
    Forced,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Started,
    /// `own_command` is false for the command on the tmux command line and for hook commands.
    BlockBegin {
        own_command: bool,
    },
    BlockLine(Vec<u8>),
    BlockEnd {
        is_error: bool,
    },
    Notification(Vec<u8>),
    /// A line outside a reply block started that is not a notification. It
    /// is the output of a command such as `run-shell`, which tmux writes
    /// after the reply block, or text of a different program when the tmux
    /// client is gone. tmux writes whole lines, so [`StreamEvent::Text`]
    /// follows immediately in the first case.
    TextStarted,
    Text(Vec<u8>),
    Ended(EndReason),
}

enum FilterState {
    Ground {
        matched: usize,
    },
    Control,
    /// After `%exit`. tmux then sends only the string terminator.
    Exiting {
        matched: usize,
    },
}

/// Splits the bytes of a PTY into terminal output and the tmux control stream.
///
/// This runs before the VT parser on purpose: the parser drops bytes above
/// `0x7f` in a DCS string and ends the string on ESC, and tmux sends both.
pub struct ControlModeFilter {
    state: FilterState,
    line: Vec<u8>,
    /// The arguments of the open `%begin` line. Reply text is not escaped, so
    /// only an `%end` or `%error` line with the same arguments closes the block.
    block: Option<Vec<u8>>,
    /// The line in `line` is outside a block and does not start with `%`.
    text_line: bool,
}

impl Default for ControlModeFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlModeFilter {
    pub fn new() -> Self {
        Self {
            state: FilterState::Ground { matched: 0 },
            line: Vec::new(),
            block: None,
            text_line: false,
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.state, FilterState::Ground { .. })
    }

    /// True when the filter holds no bytes, so input without ESC needs no filtering.
    pub fn is_idle(&self) -> bool {
        matches!(self.state, FilterState::Ground { matched: 0 })
    }

    pub fn push(&mut self, input: &[u8], passthrough: &mut Vec<u8>, events: &mut Vec<StreamEvent>) {
        let mut rest = input;
        while let Some(&byte) = rest.first() {
            match self.state {
                FilterState::Ground { matched: 0 } if byte != ESCAPE => {
                    let end = rest
                        .iter()
                        .position(|&byte| byte == ESCAPE)
                        .unwrap_or(rest.len());
                    let (plain, remaining) = rest.split_at(end);
                    passthrough.extend_from_slice(plain);
                    rest = remaining;
                }
                FilterState::Ground { matched } => {
                    if START_SEQUENCE.get(matched) == Some(&byte) {
                        rest = &rest[1..];
                        if matched + 1 == START_SEQUENCE.len() {
                            self.state = FilterState::Control;
                            self.line.clear();
                            self.block = None;
                            events.push(StreamEvent::Started);
                        } else {
                            self.state = FilterState::Ground {
                                matched: matched + 1,
                            };
                        }
                    } else {
                        // The held bytes were not a start sequence. The current byte is
                        // examined again, because it can be the ESC of a real one.
                        passthrough.extend_from_slice(&START_SEQUENCE[..matched]);
                        self.state = FilterState::Ground { matched: 0 };
                    }
                }
                FilterState::Control => {
                    if self.line.is_empty() && self.block.is_none() {
                        if byte == b'\r' || byte == b'\n' {
                            rest = &rest[1..];
                            continue;
                        }
                        // Every notification starts with `%`. The receiver is told
                        // about other text before its line end, because a shell prompt
                        // after the end of the tmux client has no line end.
                        if byte != b'%' {
                            self.text_line = true;
                            events.push(StreamEvent::TextStarted);
                        }
                    }
                    match rest.iter().position(|&byte| byte == b'\n') {
                        Some(index) => {
                            self.line.extend_from_slice(&rest[..index]);
                            rest = &rest[index + 1..];
                            self.finish_line(passthrough, events);
                        }
                        None => {
                            self.line.extend_from_slice(rest);
                            rest = &[];
                        }
                    }
                    if self.line.len() > MAX_LINE_LENGTH {
                        self.end(EndReason::BrokenStream, events);
                    }
                }
                FilterState::Exiting { matched } => {
                    if STRING_TERMINATOR.get(matched) == Some(&byte) {
                        rest = &rest[1..];
                        if matched + 1 == STRING_TERMINATOR.len() {
                            self.end(EndReason::Exit, events);
                        } else {
                            self.state = FilterState::Exiting {
                                matched: matched + 1,
                            };
                        }
                    } else {
                        passthrough.extend_from_slice(&STRING_TERMINATOR[..matched]);
                        self.end(EndReason::Exit, events);
                    }
                }
            }
        }
    }

    /// Leaves control mode without a message from tmux.
    pub fn force_end(&mut self, passthrough: &mut Vec<u8>, events: &mut Vec<StreamEvent>) {
        if !self.is_active() {
            return;
        }
        if self.block.is_none() {
            passthrough.extend_from_slice(&self.line);
        }
        self.end(EndReason::Forced, events);
    }

    fn end(&mut self, reason: EndReason, events: &mut Vec<StreamEvent>) {
        self.state = FilterState::Ground { matched: 0 };
        self.line.clear();
        self.block = None;
        self.text_line = false;
        events.push(StreamEvent::Ended(reason));
    }

    fn finish_line(&mut self, passthrough: &mut Vec<u8>, events: &mut Vec<StreamEvent>) {
        let mut line = std::mem::take(&mut self.line);
        // tmux sets ONLCR on the client terminal, so each line ends with CR LF.
        if line.last() == Some(&b'\r') {
            line.pop();
        }

        if std::mem::take(&mut self.text_line) {
            // The terminal keeps the text, where it shows after control mode.
            passthrough.extend_from_slice(&line);
            passthrough.extend_from_slice(b"\r\n");
            events.push(StreamEvent::Text(line));
            return;
        }

        if let Some(block) = &self.block {
            let end = line
                .strip_prefix(b"%end ")
                .map(|arguments| (arguments, false))
                .or_else(|| {
                    line.strip_prefix(b"%error ")
                        .map(|arguments| (arguments, true))
                });
            match end {
                Some((arguments, is_error)) if arguments == block.as_slice() => {
                    self.block = None;
                    events.push(StreamEvent::BlockEnd { is_error });
                }
                _ => events.push(StreamEvent::BlockLine(line)),
            }
            return;
        }

        if let Some(arguments) = line.strip_prefix(b"%begin ") {
            let flags = arguments
                .rsplit(|&byte| byte == b' ')
                .next()
                .and_then(|flags| std::str::from_utf8(flags).ok())
                .and_then(|flags| flags.parse::<u32>().ok())
                .unwrap_or(0);
            self.block = Some(arguments.to_vec());
            events.push(StreamEvent::BlockBegin {
                own_command: flags & 1 != 0,
            });
        } else if line == b"%exit" || line.starts_with(b"%exit ") {
            events.push(StreamEvent::Notification(line));
            self.state = FilterState::Exiting { matched: 0 };
        } else {
            events.push(StreamEvent::Notification(line));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notification {
    Output {
        pane: PaneId,
        data: Vec<u8>,
    },
    Pause(PaneId),
    Continue(PaneId),
    LayoutChange {
        window: WindowId,
        layout: String,
        visible_layout: String,
        flags: String,
    },
    /// A window was added or closed. tmux sends an add and a close for a window
    /// that only moves, and nothing for a swap, so the receiver must list the
    /// windows again and not trust the single event.
    WindowsChanged,
    WindowRenamed {
        window: WindowId,
        name: String,
    },
    WindowPaneChanged {
        window: WindowId,
        pane: PaneId,
    },
    SessionChanged {
        session: SessionId,
        name: String,
    },
    SessionRenamed {
        /// Old tmux versions send only the name.
        session: Option<SessionId>,
        name: String,
    },
    SessionWindowChanged {
        session: SessionId,
        window: WindowId,
    },
    SubscriptionChanged {
        name: String,
        pane: Option<PaneId>,
        value: String,
    },
    Exit {
        reason: Option<String>,
    },
    Other,
}

impl Notification {
    pub fn parse(line: &[u8]) -> Self {
        let (name, arguments) = split_once(line, b" ").unwrap_or((line, b""));
        Self::parse_arguments(name, arguments).unwrap_or(Self::Other)
    }

    fn parse_arguments(name: &[u8], arguments: &[u8]) -> Option<Self> {
        Some(match name {
            b"%output" => {
                let (pane, data) = split_once(arguments, b" ").unwrap_or((arguments, b""));
                Self::Output {
                    pane: parse_id(pane, PaneId::parse)?,
                    data: decode_escaped(data),
                }
            }
            b"%extended-output" => {
                // More fields can come before the colon in later tmux versions.
                let (head, data) = split_once(arguments, b" : ")?;
                let pane = head.split(|&byte| byte == b' ').next()?;
                Self::Output {
                    pane: parse_id(pane, PaneId::parse)?,
                    data: decode_escaped(data),
                }
            }
            b"%pause" => Self::Pause(parse_id(arguments, PaneId::parse)?),
            b"%continue" => Self::Continue(parse_id(arguments, PaneId::parse)?),
            b"%layout-change" => {
                let text = std::str::from_utf8(arguments).ok()?;
                let mut fields = text.splitn(4, ' ');
                Self::LayoutChange {
                    window: WindowId::parse(fields.next()?)?,
                    layout: fields.next()?.to_string(),
                    visible_layout: fields.next()?.to_string(),
                    flags: fields.next().unwrap_or_default().to_string(),
                }
            }
            b"%window-add"
            | b"%window-close"
            | b"%unlinked-window-add"
            | b"%unlinked-window-close" => Self::WindowsChanged,
            b"%window-renamed" => {
                let (window, name) = split_once(arguments, b" ").unwrap_or((arguments, b""));
                Self::WindowRenamed {
                    window: parse_id(window, WindowId::parse)?,
                    name: String::from_utf8_lossy(name).into_owned(),
                }
            }
            b"%window-pane-changed" => {
                let (window, pane) = split_once(arguments, b" ")?;
                Self::WindowPaneChanged {
                    window: parse_id(window, WindowId::parse)?,
                    pane: parse_id(pane, PaneId::parse)?,
                }
            }
            b"%session-changed" => {
                let (session, name) = split_once(arguments, b" ").unwrap_or((arguments, b""));
                Self::SessionChanged {
                    session: parse_id(session, SessionId::parse)?,
                    name: String::from_utf8_lossy(name).into_owned(),
                }
            }
            b"%session-renamed" => {
                let session_and_name = split_once(arguments, b" ")
                    .and_then(|(session, name)| Some((parse_id(session, SessionId::parse)?, name)));
                let (session, name) = match session_and_name {
                    Some((session, name)) => (Some(session), name),
                    None => (None, arguments),
                };
                Self::SessionRenamed {
                    session,
                    name: String::from_utf8_lossy(name).into_owned(),
                }
            }
            b"%session-window-changed" => {
                let (session, window) = split_once(arguments, b" ")?;
                Self::SessionWindowChanged {
                    session: parse_id(session, SessionId::parse)?,
                    window: parse_id(window, WindowId::parse)?,
                }
            }
            b"%subscription-changed" => {
                let (head, value) = split_once(arguments, b" : ")
                    .or_else(|| Some((arguments.strip_suffix(b" :")?, b"".as_slice())))?;
                let head = std::str::from_utf8(head).ok()?;
                let mut fields = head.split(' ');
                let name = fields.next()?.to_string();
                Self::SubscriptionChanged {
                    name,
                    pane: fields.nth(3).and_then(PaneId::parse),
                    value: String::from_utf8_lossy(value).into_owned(),
                }
            }
            b"%exit" => Self::Exit {
                reason: (!arguments.is_empty())
                    .then(|| String::from_utf8_lossy(arguments).into_owned()),
            },
            _ => return None,
        })
    }
}

fn split_once<'a>(bytes: &'a [u8], separator: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let index = bytes
        .windows(separator.len())
        .position(|window| window == separator)?;
    Some((&bytes[..index], &bytes[index + separator.len()..]))
}

fn parse_id<T>(bytes: &[u8], parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    parse(std::str::from_utf8(bytes).ok()?)
}

/// Decodes the `\ooo` escapes of `%output` and of `capture-pane -C`.
///
/// tmux escapes only bytes below `0x20` and the backslash. All other bytes are
/// raw, and one line can end in the middle of a UTF-8 character, so the result
/// is bytes and not text.
pub fn decode_escaped(data: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'\\'
            && let Some(digits) = tail.get(..3)
            && let Some(value) = octal_byte(digits)
        {
            decoded.push(value);
            rest = &tail[3..];
        } else {
            decoded.push(byte);
            rest = tail;
        }
    }
    decoded
}

fn octal_byte(digits: &[u8]) -> Option<u8> {
    let mut value: u32 = 0;
    for &digit in digits {
        if !(b'0'..=b'7').contains(&digit) {
            return None;
        }
        value = value * 8 + u32::from(digit - b'0');
    }
    u8::try_from(value).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDirection {
    /// Children are side by side. tmux calls this a horizontal layout (`split-window -h`).
    LeftRight,
    /// Children are one above the other (`split-window -v`).
    TopBottom,
}

/// Position and size in terminal cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellGeometry {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutCell {
    Pane {
        pane: PaneId,
        geometry: CellGeometry,
    },
    Split {
        direction: SplitDirection,
        geometry: CellGeometry,
        children: Vec<LayoutCell>,
    },
}

impl LayoutCell {
    pub fn geometry(&self) -> CellGeometry {
        match self {
            Self::Pane { geometry, .. } | Self::Split { geometry, .. } => *geometry,
        }
    }

    fn collect_panes(&self, panes: &mut Vec<(PaneId, CellGeometry)>) {
        match self {
            Self::Pane { pane, geometry } => panes.push((*pane, *geometry)),
            Self::Split { children, .. } => {
                for child in children {
                    child.collect_panes(panes);
                }
            }
        }
    }
}

/// The tiled panes of one tmux window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowLayout {
    pub width: u32,
    pub height: u32,
    /// `None` when all panes of the window are floating panes.
    pub root: Option<LayoutCell>,
    pub active_pane: Option<PaneId>,
}

#[derive(Deserialize)]
struct RawLayout {
    #[serde(rename = "V")]
    version: u64,
    #[serde(rename = "L")]
    root: RawCell,
}

#[derive(Deserialize)]
struct RawCell {
    #[serde(rename = "t")]
    kind: String,
    #[serde(rename = "w")]
    width: u32,
    #[serde(rename = "h")]
    height: u32,
    #[serde(rename = "x", default)]
    x: i64,
    #[serde(rename = "y", default)]
    y: i64,
    #[serde(rename = "c", default)]
    children: Vec<RawCell>,
    #[serde(rename = "I")]
    pane: Option<String>,
    #[serde(rename = "a", default)]
    active: bool,
    /// Only a floating pane has a z-index.
    #[serde(rename = "z")]
    z_index: Option<u64>,
}

impl WindowLayout {
    /// Reads the JSON layout format that tmux 3.8 sends to clients with the
    /// `new-layouts` flag.
    pub fn parse(text: &str) -> Result<Self> {
        if !text.starts_with('{') {
            bail!("not a JSON layout");
        }
        let raw: RawLayout = serde_json::from_str(text).context("invalid tmux layout")?;
        if raw.version != 2 {
            bail!("unsupported tmux layout version {}", raw.version);
        }
        let width = raw.root.width;
        let height = raw.root.height;
        let mut active_pane = None;
        let root = convert_cell(raw.root, &mut active_pane)?;
        Ok(Self {
            width,
            height,
            root,
            active_pane,
        })
    }

    pub fn panes(&self) -> Vec<(PaneId, CellGeometry)> {
        let mut panes = Vec::new();
        if let Some(root) = &self.root {
            root.collect_panes(&mut panes);
        }
        panes
    }
}

/// Removes floating panes, which Zed does not show. A split that keeps one
/// child becomes that child, and a split that keeps none goes away. tmux does
/// the same when it writes the old layout format.
fn convert_cell(raw: RawCell, active_pane: &mut Option<PaneId>) -> Result<Option<LayoutCell>> {
    let geometry = CellGeometry {
        x: u32::try_from(raw.x).unwrap_or(0),
        y: u32::try_from(raw.y).unwrap_or(0),
        width: raw.width,
        height: raw.height,
    };
    let direction = match raw.kind.as_str() {
        "p" => {
            if raw.z_index.is_some() {
                return Ok(None);
            }
            let pane = raw
                .pane
                .as_deref()
                .and_then(PaneId::parse)
                .context("tmux layout pane without an id")?;
            if raw.active {
                *active_pane = Some(pane);
            }
            return Ok(Some(LayoutCell::Pane { pane, geometry }));
        }
        "h" => SplitDirection::LeftRight,
        "v" => SplitDirection::TopBottom,
        other => bail!("unknown tmux layout cell type {other:?}"),
    };

    let mut children = Vec::with_capacity(raw.children.len());
    for child in raw.children {
        if let Some(child) = convert_cell(child, active_pane)? {
            children.push(child);
        }
    }
    Ok(match children.len() {
        0 => None,
        1 => children.pop(),
        _ => Some(LayoutCell::Split {
            direction,
            geometry,
            children,
        }),
    })
}

pub const LIST_WINDOWS_COMMAND: &str = "list-windows -F '#{window_id} #{window_index} #{window_active} #{window_raw_flags} #{window_layout} #{window_visible_layout} #{window_name}'";

/// One line of the reply to [`LIST_WINDOWS_COMMAND`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowEntry {
    pub id: WindowId,
    pub index: u32,
    pub active: bool,
    pub zoomed: bool,
    pub layout: String,
    pub visible_layout: String,
    pub name: String,
}

impl WindowEntry {
    pub fn parse(line: &str) -> Option<Self> {
        // The name is free text, so it is the last field.
        let mut fields = line.splitn(7, ' ');
        let id = WindowId::parse(fields.next()?)?;
        let index = fields.next()?.parse().ok()?;
        let active = fields.next()? == "1";
        let flags = fields.next()?;
        Some(Self {
            id,
            index,
            active,
            zoomed: flags.contains('Z'),
            layout: fields.next()?.to_string(),
            visible_layout: fields.next()?.to_string(),
            name: fields.next().unwrap_or_default().to_string(),
        })
    }
}

const PANE_STATE_FORMAT: &str = "#{cursor_x} #{cursor_y} #{scroll_region_upper} #{scroll_region_lower} #{alternate_on} #{alternate_saved_x} #{alternate_saved_y} #{cursor_flag} #{insert_flag} #{keypad_cursor_flag} #{keypad_flag} #{wrap_flag} #{origin_flag} #{mouse_standard_flag} #{mouse_button_flag} #{mouse_all_flag} #{mouse_utf8_flag} #{mouse_sgr_flag} #{bracket_paste_flag} #{pane_width} #{pane_height} #{history_size} #{pane_tabs}";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneState {
    pub cursor_x: u32,
    pub cursor_y: u32,
    pub scroll_region_upper: u32,
    pub scroll_region_lower: u32,
    pub alternate_on: bool,
    pub alternate_saved_x: u32,
    pub alternate_saved_y: u32,
    pub cursor_visible: bool,
    pub insert: bool,
    pub application_cursor_keys: bool,
    pub application_keypad: bool,
    pub wrap: bool,
    pub origin: bool,
    pub mouse_standard: bool,
    pub mouse_button: bool,
    pub mouse_all: bool,
    pub mouse_utf8: bool,
    pub mouse_sgr: bool,
    pub bracketed_paste: bool,
    pub width: u32,
    pub height: u32,
    pub history_size: u32,
    pub tab_stops: Vec<u32>,
}

impl PaneState {
    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let mut number = || -> Option<u32> { Some(fields.next()?.parse().unwrap_or(0)) };
        let mut state = Self {
            cursor_x: number()?,
            cursor_y: number()?,
            scroll_region_upper: number()?,
            scroll_region_lower: number()?,
            alternate_on: number()? != 0,
            alternate_saved_x: number()?,
            alternate_saved_y: number()?,
            cursor_visible: number()? != 0,
            insert: number()? != 0,
            application_cursor_keys: number()? != 0,
            application_keypad: number()? != 0,
            wrap: number()? != 0,
            origin: number()? != 0,
            mouse_standard: number()? != 0,
            mouse_button: number()? != 0,
            mouse_all: number()? != 0,
            mouse_utf8: number()? != 0,
            mouse_sgr: number()? != 0,
            bracketed_paste: number()? != 0,
            width: number()?,
            height: number()?,
            history_size: number()?,
            tab_stops: Vec::new(),
        };
        state.tab_stops = fields
            .next()
            .unwrap_or_default()
            .split(',')
            .filter_map(|stop| stop.parse().ok())
            .collect();
        Some(state)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotPart {
    Continue,
    GateOff,
    History,
    SavedScreen,
    ScreenRows,
    State,
    Screen,
    Pending,
    GateOn,
}

/// The commands that read the full state of one pane.
///
/// tmux sends no pane content at attach. The `off` command stops the `%output`
/// of the pane and the last command starts it again, so the captured state and
/// the later output have no gap and no overlap. The caller must send all
/// commands in one write, so that tmux runs them without pane output between
/// them.
pub fn snapshot_commands(pane: PaneId, history_limit: usize) -> Vec<(SnapshotPart, String)> {
    vec![
        // tmux can have paused the pane, also before Zed knew the pane. The
        // last command does not end a pause. For a pane that is not paused,
        // this command does nothing.
        (SnapshotPart::Continue, continue_pane_command(pane)),
        (
            SnapshotPart::GateOff,
            format!("refresh-client -A '{pane}:off'"),
        ),
        (
            SnapshotPart::History,
            format!("capture-pane -p -e -J -t {pane} -S -{history_limit} -E -1"),
        ),
        (
            SnapshotPart::SavedScreen,
            format!("capture-pane -p -e -J -a -q -t {pane}"),
        ),
        (
            SnapshotPart::ScreenRows,
            format!("capture-pane -p -e -N -t {pane}"),
        ),
        (
            SnapshotPart::State,
            format!("display-message -p -t {pane} '{PANE_STATE_FORMAT}'"),
        ),
        (
            SnapshotPart::Screen,
            format!("capture-pane -p -e -J -t {pane}"),
        ),
        (
            SnapshotPart::Pending,
            format!("capture-pane -p -P -C -t {pane}"),
        ),
        (
            SnapshotPart::GateOn,
            format!("refresh-client -A '{pane}:on'"),
        ),
    ]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneSnapshot {
    pub state: Option<PaneState>,
    /// Lines above the screen, with wrapped lines joined.
    pub history: Vec<Vec<u8>>,
    /// The screen in use, with wrapped lines joined.
    pub screen: Vec<Vec<u8>>,
    /// The main screen while the alternate screen is in use.
    pub saved_screen: Vec<Vec<u8>>,
    /// The screen in use, one line for each row. Unlike the joined form, this
    /// keeps cells that a program erased with a background color.
    pub screen_rows: Vec<Vec<u8>>,
    /// Bytes of an escape sequence that the program did not complete yet.
    pub pending: Vec<u8>,
}

impl PaneSnapshot {
    pub fn set_part(&mut self, part: SnapshotPart, lines: Vec<Vec<u8>>) {
        match part {
            SnapshotPart::Continue | SnapshotPart::GateOff | SnapshotPart::GateOn => {}
            SnapshotPart::History => self.history = lines,
            SnapshotPart::SavedScreen => self.saved_screen = lines,
            SnapshotPart::ScreenRows => self.screen_rows = lines,
            SnapshotPart::Screen => self.screen = lines,
            SnapshotPart::State => {
                self.state = lines
                    .first()
                    .and_then(|line| std::str::from_utf8(line).ok())
                    .and_then(PaneState::parse);
            }
            SnapshotPart::Pending => {
                self.pending = lines
                    .first()
                    .map(|line| decode_escaped(line))
                    .unwrap_or_default();
            }
        }
    }

    /// Builds the bytes that put an emulator of the same size into the captured state.
    pub fn restore_sequence(&self) -> Vec<u8> {
        // A full reset first: a pane can get a second snapshot after a pause.
        let mut sequence = b"\x1bc".to_vec();
        let Some(state) = &self.state else {
            write_lines(&mut sequence, &self.screen);
            return sequence;
        };

        // Before the content, because the captured lines can have tab characters.
        if !state.tab_stops.is_empty() {
            sequence.extend_from_slice(b"\x1b[3g");
            for stop in &state.tab_stops {
                write_cursor_position(&mut sequence, 0, *stop);
                sequence.extend_from_slice(b"\x1bH");
            }
            sequence.extend_from_slice(b"\x1b[H");
        }

        let main_screen = if state.alternate_on {
            &self.saved_screen
        } else {
            &self.screen
        };
        // Without history, tmux clamps the history range to the first screen line.
        if state.history_size > 0 {
            write_lines(&mut sequence, &self.history);
            // Each capture starts with the default colors, so the colors of
            // the last history line must not go on into the screen.
            sequence.extend_from_slice(b"\x1b[0m\r\n");
        }
        write_lines(&mut sequence, main_screen);
        sequence.extend_from_slice(b"\x1b[0m");

        if state.alternate_on {
            // The switch to the alternate screen saves this cursor position.
            write_cursor_position(
                &mut sequence,
                state.alternate_saved_y,
                state.alternate_saved_x,
            );
            sequence.extend_from_slice(b"\x1b[?1049h\x1b[H");
            write_lines(&mut sequence, &self.screen_rows);
            sequence.extend_from_slice(b"\x1b[0m");
        }

        let full_region = state.scroll_region_upper == 0
            && state.scroll_region_lower.saturating_add(1) >= state.height;
        if !full_region {
            sequence.extend_from_slice(
                format!(
                    "\x1b[{};{}r",
                    state.scroll_region_upper.saturating_add(1),
                    state.scroll_region_lower.saturating_add(1)
                )
                .as_bytes(),
            );
        }

        let modes: [(bool, &[u8]); 11] = [
            (state.insert, b"\x1b[4h"),
            (state.application_cursor_keys, b"\x1b[?1h"),
            (state.application_keypad, b"\x1b="),
            (!state.wrap, b"\x1b[?7l"),
            (state.mouse_standard, b"\x1b[?1000h"),
            (state.mouse_button, b"\x1b[?1002h"),
            (state.mouse_all, b"\x1b[?1003h"),
            (state.mouse_utf8, b"\x1b[?1005h"),
            (state.mouse_sgr, b"\x1b[?1006h"),
            (state.bracketed_paste, b"\x1b[?2004h"),
            (!state.cursor_visible, b"\x1b[?25l"),
        ];
        for (enabled, mode_sequence) in modes {
            if enabled {
                sequence.extend_from_slice(mode_sequence);
            }
        }

        // tmux reports the cursor row on the screen. In origin mode the cursor
        // position sequence counts from the top of the scroll region.
        let cursor_row = if state.origin {
            sequence.extend_from_slice(b"\x1b[?6h");
            state.cursor_y.saturating_sub(state.scroll_region_upper)
        } else {
            state.cursor_y
        };
        write_cursor_position(&mut sequence, cursor_row, state.cursor_x);

        sequence.extend_from_slice(&self.pending);
        sequence
    }
}

fn write_lines(sequence: &mut Vec<u8>, lines: &[Vec<u8>]) {
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            sequence.extend_from_slice(b"\r\n");
        }
        sequence.extend_from_slice(line);
    }
}

fn write_cursor_position(sequence: &mut Vec<u8>, row: u32, column: u32) {
    sequence.extend_from_slice(
        format!(
            "\x1b[{};{}H",
            row.saturating_add(1),
            column.saturating_add(1)
        )
        .as_bytes(),
    );
}

/// Quotes text for one argument of a tmux command.
///
/// tmux reads each input line of a control client as a command, so text that
/// comes from the user or from the stream must never reach a command without
/// this. Inside single quotes the tmux parser has no special characters.
pub fn quote_argument(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for character in text.chars() {
        match character {
            '\'' => quoted.push_str("'\\''"),
            character if character.is_control() => {}
            character => quoted.push(character),
        }
    }
    quoted.push('\'');
    quoted
}

/// Quotes a name for `rename-window` and `rename-session`, which expand `#` formats.
pub fn quote_name(name: &str) -> String {
    quote_argument(&name.replace('#', "##"))
}

/// Makes one command line from text that the user typed as a tmux command.
pub fn sanitize_command_line(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// `send-keys -H` writes the exact bytes to the pane, so one form serves keys,
/// pasted text, and mouse reports, and no byte needs quoting.
pub fn send_keys_commands(pane: PaneId, bytes: &[u8]) -> Vec<String> {
    use std::fmt::Write as _;

    bytes
        .chunks(SEND_KEYS_CHUNK_SIZE)
        .map(|chunk| {
            let mut command = format!("send-keys -H -t {pane}");
            for byte in chunk {
                // Writing to a `String` cannot fail.
                write!(command, " {byte:02x}").ok();
            }
            command
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn flag(self) -> &'static str {
        match self {
            Self::Left => "-L",
            Self::Right => "-R",
            Self::Up => "-U",
            Self::Down => "-D",
        }
    }
}

/// A tmux command that Zed sends for a user action.
///
/// Targets are typed ids and names are quoted in [`TmuxCommand::to_command_line`],
/// so text from the user or from the stream cannot become a second command.
/// Without a target, tmux uses its own current window and active pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TmuxCommand {
    NewWindow,
    SplitWindow {
        direction: SplitDirection,
        target: Option<PaneId>,
    },
    KillPane {
        target: Option<PaneId>,
    },
    KillWindow {
        target: Option<WindowId>,
    },
    NextWindow,
    PreviousWindow,
    LastWindow,
    SelectWindow(WindowId),
    SelectWindowIndex(u32),
    SelectPane(PaneId),
    SelectPaneInDirection(Direction),
    SelectNextPane,
    LastPane,
    ResizePaneZoom {
        target: Option<PaneId>,
    },
    ResizePaneBy {
        direction: Direction,
        cells: u32,
    },
    ResizePaneTo {
        target: PaneId,
        columns: Option<u32>,
        rows: Option<u32>,
    },
    SwapPaneWithPrevious,
    SwapPaneWithNext,
    SwapPanes {
        source: PaneId,
        target: PaneId,
    },
    BreakPane {
        target: Option<PaneId>,
    },
    JoinPane {
        source: PaneId,
        target: PaneId,
        direction: SplitDirection,
        before: bool,
    },
    /// Moves a pane to another window, next to the active pane of that window.
    MovePaneToWindow {
        source: PaneId,
        target: WindowId,
    },
    NextLayout,
    RotateWindow,
    RenameWindow {
        target: Option<WindowId>,
        name: String,
    },
    RenameSession {
        name: String,
    },
    MoveWindow {
        source: WindowId,
        target: WindowId,
        before: bool,
    },
    DetachClient,
}

impl TmuxCommand {
    pub fn to_command_line(&self) -> String {
        fn with_target(command: &str, flag: &str, target: Option<impl fmt::Display>) -> String {
            match target {
                Some(target) => format!("{command} {flag} {target}"),
                None => command.to_string(),
            }
        }
        fn split_flag(direction: SplitDirection) -> &'static str {
            match direction {
                SplitDirection::LeftRight => "-h",
                SplitDirection::TopBottom => "-v",
            }
        }

        match self {
            Self::NewWindow => "new-window".to_string(),
            Self::SplitWindow { direction, target } => with_target(
                &format!("split-window {}", split_flag(*direction)),
                "-t",
                *target,
            ),
            Self::KillPane { target } => with_target("kill-pane", "-t", *target),
            Self::KillWindow { target } => with_target("kill-window", "-t", *target),
            Self::NextWindow => "next-window".to_string(),
            Self::PreviousWindow => "previous-window".to_string(),
            Self::LastWindow => "last-window".to_string(),
            Self::SelectWindow(window) => format!("select-window -t {window}"),
            Self::SelectWindowIndex(index) => format!("select-window -t :{index}"),
            Self::SelectPane(pane) => format!("select-pane -t {pane}"),
            Self::SelectPaneInDirection(direction) => {
                format!("select-pane {}", direction.flag())
            }
            Self::SelectNextPane => "select-pane -t :.+".to_string(),
            Self::LastPane => "last-pane".to_string(),
            Self::ResizePaneZoom { target } => with_target("resize-pane -Z", "-t", *target),
            Self::ResizePaneBy { direction, cells } => {
                format!("resize-pane {} {cells}", direction.flag())
            }
            Self::ResizePaneTo {
                target,
                columns,
                rows,
            } => {
                let mut command = format!("resize-pane -t {target}");
                if let Some(columns) = columns {
                    command.push_str(&format!(" -x {columns}"));
                }
                if let Some(rows) = rows {
                    command.push_str(&format!(" -y {rows}"));
                }
                command
            }
            Self::SwapPaneWithPrevious => "swap-pane -U".to_string(),
            Self::SwapPaneWithNext => "swap-pane -D".to_string(),
            Self::SwapPanes { source, target } => format!("swap-pane -s {source} -t {target}"),
            Self::BreakPane { target } => with_target("break-pane", "-s", *target),
            Self::JoinPane {
                source,
                target,
                direction,
                before,
            } => format!(
                "join-pane {}{} -s {source} -t {target}",
                split_flag(*direction),
                if *before { " -b" } else { "" }
            ),
            Self::MovePaneToWindow { source, target } => {
                format!("join-pane -s {source} -t {target}")
            }
            Self::NextLayout => "next-layout".to_string(),
            Self::RotateWindow => "rotate-window".to_string(),
            Self::RenameWindow { target, name } => {
                format!(
                    "{} {}",
                    with_target("rename-window", "-t", *target),
                    quote_name(name)
                )
            }
            Self::RenameSession { name } => format!("rename-session {}", quote_name(name)),
            Self::MoveWindow {
                source,
                target,
                before,
            } => format!(
                "move-window {} -s {source} -t {target}",
                if *before { "-b" } else { "-a" }
            ),
            Self::DetachClient => "detach-client".to_string(),
        }
    }
}

/// Makes tmux send the output of a paused pane again. See [`PAUSE_AFTER_SECONDS`].
pub fn continue_pane_command(pane: PaneId) -> String {
    format!("refresh-client -A '{pane}:continue'")
}

/// Gives tmux the colors of the terminal for one pane, in the form of the
/// answers to the OSC 10 and OSC 11 queries. tmux then answers these queries
/// of the programs in the pane, which use them to select a light or dark theme.
pub fn color_report_commands(
    pane: PaneId,
    foreground: [u8; 3],
    background: [u8; 3],
) -> [String; 2] {
    let report = |code: u8, [red, green, blue]: [u8; 3]| {
        format!(
            "refresh-client -r \"{pane}:\\033]{code};rgb:{red:02x}{red:02x}/{green:02x}{green:02x}/{blue:02x}{blue:02x}\\007\""
        )
    };
    [report(10, foreground), report(11, background)]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TitleSequenceState {
    #[default]
    Ground,
    Escape,
    Title,
    TitleEscape,
}

/// Removes the window title sequence of GNU screen, `ESC k <title> ESC \`, from pane output.
///
/// Inside tmux, `TERM` is `tmux` or `screen`, so shells send this sequence.
/// tmux reads it as the window name. The emulator of Zed does not know the
/// sequence and would print the title as text.
#[derive(Default)]
pub struct TitleSequenceFilter {
    state: TitleSequenceState,
}

impl TitleSequenceFilter {
    pub fn filter<'a>(&mut self, input: &'a [u8]) -> Cow<'a, [u8]> {
        if self.state == TitleSequenceState::Ground && !input.contains(&ESCAPE) {
            return Cow::Borrowed(input);
        }
        let mut output = Vec::with_capacity(input.len());
        for &byte in input {
            self.push(byte, &mut output);
        }
        Cow::Owned(output)
    }

    fn push(&mut self, byte: u8, output: &mut Vec<u8>) {
        match self.state {
            TitleSequenceState::Ground => {
                if byte == ESCAPE {
                    self.state = TitleSequenceState::Escape;
                } else {
                    output.push(byte);
                }
            }
            TitleSequenceState::Escape => {
                if byte == b'k' {
                    self.state = TitleSequenceState::Title;
                } else {
                    output.push(ESCAPE);
                    if byte != ESCAPE {
                        output.push(byte);
                        self.state = TitleSequenceState::Ground;
                    }
                }
            }
            TitleSequenceState::Title => {
                if byte == ESCAPE {
                    self.state = TitleSequenceState::TitleEscape;
                }
            }
            TitleSequenceState::TitleEscape => {
                if byte == b'\\' {
                    self.state = TitleSequenceState::Ground;
                } else {
                    // An ESC without a backslash ends the title and starts a new sequence.
                    self.state = TitleSequenceState::Escape;
                    self.push(byte, output);
                }
            }
        }
    }
}

/// Makes tmux send a notification when the program or the directory of a pane can have changed.
///
/// The value has only numbers. tmux does not escape the value of a
/// subscription, so a directory name with a line break in it would otherwise
/// add lines to the stream that Zed reads as notifications. The receiver asks
/// for the names with [`pane_info_command`], whose reply is inside a block.
pub fn pane_info_subscription_command() -> String {
    format!(
        "refresh-client -B '{PANE_INFO_SUBSCRIPTION}:%*:#{{n:pane_current_command}} #{{n:pane_current_path}} #{{cursor_y}} #{{history_size}}'"
    )
}

pub fn pane_info_command(pane: PaneId) -> String {
    format!("display-message -p -t {pane} '#{{pane_current_command}}|#{{pane_current_path}}'")
}

/// Splits the reply to [`pane_info_command`] into command and working directory.
pub fn parse_pane_info(value: &str) -> (&str, &str) {
    value.split_once('|').unwrap_or((value, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(filter: &mut ControlModeFilter, chunks: &[&[u8]]) -> (Vec<u8>, Vec<StreamEvent>) {
        let mut passthrough = Vec::new();
        let mut events = Vec::new();
        for chunk in chunks {
            filter.push(chunk, &mut passthrough, &mut events);
        }
        (passthrough, events)
    }

    fn notification(text: &str) -> StreamEvent {
        StreamEvent::Notification(text.as_bytes().to_vec())
    }

    // Recorded from tmux 3.6 with `tmux -CC new-session`, then `detach-client`.
    const ATTACH_AND_DETACH: &[u8] = b"$ tmux -CC\r\n\x1bP1000p%begin 1796580109 272 0\r\n%end 1796580109 272 0\r\n%window-add @0\r\n%sessions-changed\r\n%session-changed $0 probe\r\n%output %0 \\033[?2004hroot@host:/# \r\n%begin 1796580114 291 1\r\n%end 1796580114 291 1\r\n%exit\r\n\x1b\\$ ";

    #[test]
    fn filter_separates_control_stream_from_terminal_output() {
        let mut filter = ControlModeFilter::new();
        let (passthrough, events) = run(&mut filter, &[ATTACH_AND_DETACH]);

        assert_eq!(passthrough, b"$ tmux -CC\r\n$ ");
        assert_eq!(
            events,
            vec![
                StreamEvent::Started,
                StreamEvent::BlockBegin { own_command: false },
                StreamEvent::BlockEnd { is_error: false },
                notification("%window-add @0"),
                notification("%sessions-changed"),
                notification("%session-changed $0 probe"),
                notification("%output %0 \\033[?2004hroot@host:/# "),
                StreamEvent::BlockBegin { own_command: true },
                StreamEvent::BlockEnd { is_error: false },
                notification("%exit"),
                StreamEvent::Ended(EndReason::Exit),
            ]
        );
        assert!(!filter.is_active());
    }

    #[test]
    fn filter_gives_the_same_result_for_every_split_point() {
        let mut filter = ControlModeFilter::new();
        let expected = run(&mut filter, &[ATTACH_AND_DETACH]);

        for split in 1..ATTACH_AND_DETACH.len() {
            let mut filter = ControlModeFilter::new();
            let (head, tail) = ATTACH_AND_DETACH.split_at(split);
            assert_eq!(
                run(&mut filter, &[head, tail]),
                expected,
                "split at {split}"
            );
        }

        let mut filter = ControlModeFilter::new();
        let single_bytes: Vec<&[u8]> = ATTACH_AND_DETACH.chunks(1).collect();
        assert_eq!(run(&mut filter, &single_bytes), expected);
    }

    #[test]
    fn filter_passes_other_escape_sequences() {
        let mut filter = ControlModeFilter::new();
        let input: &[u8] = b"a\x1b[31mb\x1bP1$r0m\x1b\\c\x1bP100\x1bP1000q\x1b";
        let (passthrough, events) = run(&mut filter, &[input]);
        // The last ESC is held, because it can start the sequence.
        assert_eq!(passthrough, &input[..input.len() - 1]);
        assert!(events.is_empty());

        let (passthrough, events) = run(&mut filter, &[b"x"]);
        assert_eq!(passthrough, b"\x1bx");
        assert!(events.is_empty());
    }

    #[test]
    fn filter_keeps_reply_text_that_looks_like_protocol() {
        let mut filter = ControlModeFilter::new();
        let (_, events) = run(
            &mut filter,
            &[b"\x1bP1000p%begin 1 2 1\r\n%exit\r\n%end 9 9 9\r\n\r\nplain \x1b[1m\xc3\xa9\r\n%error 1 2 1\r\n"],
        );
        assert_eq!(
            events,
            vec![
                StreamEvent::Started,
                StreamEvent::BlockBegin { own_command: true },
                StreamEvent::BlockLine(b"%exit".to_vec()),
                StreamEvent::BlockLine(b"%end 9 9 9".to_vec()),
                StreamEvent::BlockLine(Vec::new()),
                StreamEvent::BlockLine(b"plain \x1b[1m\xc3\xa9".to_vec()),
                StreamEvent::BlockEnd { is_error: true },
            ]
        );
        assert!(filter.is_active());
    }

    #[test]
    fn filter_reports_text_that_is_not_protocol() {
        let mut filter = ControlModeFilter::new();
        // Recorded from tmux 3.6: the output of `run-shell 'echo hello'` comes after its block.
        let (passthrough, events) = run(
            &mut filter,
            &[b"\x1bP1000p%begin 1 2 1\r\n%end 1 2 1\r\nhello\r\n%sessions-changed\r\n"],
        );
        assert_eq!(passthrough, b"hello\r\n");
        assert_eq!(
            events,
            vec![
                StreamEvent::Started,
                StreamEvent::BlockBegin { own_command: true },
                StreamEvent::BlockEnd { is_error: false },
                StreamEvent::TextStarted,
                StreamEvent::Text(b"hello".to_vec()),
                notification("%sessions-changed"),
            ]
        );
        assert!(filter.is_active());

        // The tmux client is gone, and the shell writes a prompt without a line end.
        let (passthrough, events) = run(&mut filter, &[b"Connection closed.\r\n$ "]);
        assert_eq!(passthrough, b"Connection closed.\r\n");
        assert_eq!(
            events,
            vec![
                StreamEvent::TextStarted,
                StreamEvent::Text(b"Connection closed.".to_vec()),
                StreamEvent::TextStarted,
            ]
        );

        let mut passthrough = Vec::new();
        let mut events = Vec::new();
        filter.force_end(&mut passthrough, &mut events);
        assert_eq!(passthrough, b"$ ");
        assert_eq!(events, vec![StreamEvent::Ended(EndReason::Forced)]);
    }

    #[test]
    fn filter_waits_for_the_terminator_after_exit() {
        let mut filter = ControlModeFilter::new();
        let (passthrough, events) = run(&mut filter, &[b"\x1bP1000p%exit server exited\r\n"]);
        assert!(passthrough.is_empty());
        assert_eq!(
            events,
            vec![StreamEvent::Started, notification("%exit server exited")]
        );
        assert!(filter.is_active());

        let (passthrough, events) = run(&mut filter, &[b"\x1b", b"\\prompt"]);
        assert_eq!(passthrough, b"prompt");
        assert_eq!(events, vec![StreamEvent::Ended(EndReason::Exit)]);
    }

    #[test]
    fn filter_can_start_again_and_can_be_forced_to_end() {
        let mut filter = ControlModeFilter::new();
        run(&mut filter, &[ATTACH_AND_DETACH]);
        let (_, events) = run(&mut filter, &[b"\x1bP1000p%begin 1 1 0\r\npartial"]);
        assert_eq!(
            events,
            vec![
                StreamEvent::Started,
                StreamEvent::BlockBegin { own_command: false }
            ]
        );

        let mut passthrough = Vec::new();
        let mut events = Vec::new();
        filter.force_end(&mut passthrough, &mut events);
        assert!(passthrough.is_empty());
        assert_eq!(events, vec![StreamEvent::Ended(EndReason::Forced)]);
        assert!(!filter.is_active());

        let (passthrough, _) = run(&mut filter, &[b"text"]);
        assert_eq!(passthrough, b"text");
    }

    #[test]
    fn decodes_octal_escapes_and_keeps_raw_bytes() {
        assert_eq!(
            decode_escaped(b"echo h\xc3\xa9llo\\015\\012\\033[?2004l\\134n"),
            b"echo h\xc3\xa9llo\r\n\x1b[?2004l\\n"
        );
        assert_eq!(decode_escaped(b"\\"), b"\\");
        assert_eq!(decode_escaped(b"\\12"), b"\\12");
        assert_eq!(decode_escaped(b"\\999\\777"), b"\\999\\777");
    }

    #[test]
    fn parses_notifications() {
        assert_eq!(
            Notification::parse(b"%output %12 a b\\015\\012"),
            Notification::Output {
                pane: PaneId(12),
                data: b"a b\r\n".to_vec()
            }
        );
        assert_eq!(
            Notification::parse(b"%extended-output %0 1234 : hi : there"),
            Notification::Output {
                pane: PaneId(0),
                data: b"hi : there".to_vec()
            }
        );
        assert_eq!(
            Notification::parse(b"%layout-change @1 {\"V\":2} {\"V\":2} *Z"),
            Notification::LayoutChange {
                window: WindowId(1),
                layout: "{\"V\":2}".to_string(),
                visible_layout: "{\"V\":2}".to_string(),
                flags: "*Z".to_string()
            }
        );
        assert_eq!(
            Notification::parse(b"%window-renamed @1 my #win"),
            Notification::WindowRenamed {
                window: WindowId(1),
                name: "my #win".to_string()
            }
        );
        assert_eq!(
            Notification::parse(b"%window-pane-changed @0 %2"),
            Notification::WindowPaneChanged {
                window: WindowId(0),
                pane: PaneId(2)
            }
        );
        assert_eq!(
            Notification::parse(b"%session-changed $3 new name"),
            Notification::SessionChanged {
                session: SessionId(3),
                name: "new name".to_string()
            }
        );
        assert_eq!(
            Notification::parse(b"%session-renamed $0 new name"),
            Notification::SessionRenamed {
                session: Some(SessionId(0)),
                name: "new name".to_string()
            }
        );
        assert_eq!(
            Notification::parse(b"%session-renamed old name"),
            Notification::SessionRenamed {
                session: None,
                name: "old name".to_string()
            }
        );
        assert_eq!(
            Notification::parse(b"%session-window-changed $2 @4"),
            Notification::SessionWindowChanged {
                session: SessionId(2),
                window: WindowId(4)
            }
        );
        assert_eq!(
            Notification::parse(b"%subscription-changed zed-pane $0 @0 0 %5 : vim|/home/me"),
            Notification::SubscriptionChanged {
                name: "zed-pane".to_string(),
                pane: Some(PaneId(5)),
                value: "vim|/home/me".to_string()
            }
        );
        assert_eq!(
            Notification::parse(b"%exit server exited"),
            Notification::Exit {
                reason: Some("server exited".to_string())
            }
        );
        assert_eq!(
            Notification::parse(b"%exit"),
            Notification::Exit { reason: None }
        );
        for line in [
            &b"%window-add @1"[..],
            b"%window-close @1",
            b"%unlinked-window-close @2",
        ] {
            assert_eq!(Notification::parse(line), Notification::WindowsChanged);
        }
        for line in [
            &b"%sessions-changed"[..],
            b"%output bad data",
            b"%output %1x data",
            b"%window-pane-changed @0",
            b"%future-notification 1 2 3",
        ] {
            assert_eq!(Notification::parse(line), Notification::Other);
        }
    }

    #[test]
    fn parses_json_layout() {
        let layout = WindowLayout::parse(
            r#"{"V":2,"L":{"t":"h","w":161,"h":48,"x":0,"y":0,"c":[{"t":"p","w":80,"h":48,"x":0,"y":0,"l":0,"i":0,"I":"%1"},{"t":"v","w":80,"h":48,"x":81,"y":0,"c":[{"t":"p","w":80,"h":24,"x":81,"y":0,"a":true,"i":1,"I":"%2"},{"t":"p","w":80,"h":23,"x":81,"y":25,"i":2,"I":"%3"}]}]}}"#,
        )
        .unwrap();

        assert_eq!((layout.width, layout.height), (161, 48));
        assert_eq!(layout.active_pane, Some(PaneId(2)));
        assert_eq!(
            layout.panes(),
            vec![
                (
                    PaneId(1),
                    CellGeometry {
                        x: 0,
                        y: 0,
                        width: 80,
                        height: 48
                    }
                ),
                (
                    PaneId(2),
                    CellGeometry {
                        x: 81,
                        y: 0,
                        width: 80,
                        height: 24
                    }
                ),
                (
                    PaneId(3),
                    CellGeometry {
                        x: 81,
                        y: 25,
                        width: 80,
                        height: 23
                    }
                ),
            ]
        );
        let Some(LayoutCell::Split {
            direction,
            children,
            ..
        }) = &layout.root
        else {
            panic!("expected a split at the root");
        };
        assert_eq!(*direction, SplitDirection::LeftRight);
        assert!(matches!(
            &children[1],
            LayoutCell::Split {
                direction: SplitDirection::TopBottom,
                ..
            }
        ));
    }

    #[test]
    fn layout_drops_floating_panes_and_collapses_splits() {
        let layout = WindowLayout::parse(
            r#"{"V":2,"L":{"t":"h","w":80,"h":24,"x":0,"y":0,"c":[{"t":"p","w":80,"h":24,"x":0,"y":0,"i":0,"I":"%1"},{"t":"p","w":40,"h":10,"x":-5,"y":3,"a":true,"i":1,"z":0,"I":"%2"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            layout.root,
            Some(LayoutCell::Pane {
                pane: PaneId(1),
                geometry: CellGeometry {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 24
                }
            })
        );
        assert_eq!(layout.active_pane, None);

        let only_floating = WindowLayout::parse(
            r#"{"V":2,"L":{"t":"p","w":80,"h":24,"x":0,"y":0,"i":0,"z":1,"I":"%1"}}"#,
        )
        .unwrap();
        assert_eq!(only_floating.root, None);
        assert!(only_floating.panes().is_empty());
    }

    #[test]
    fn layout_rejects_other_formats() {
        assert!(WindowLayout::parse("b25d,80x24,0,0,0").is_err());
        assert!(WindowLayout::parse(r#"{"V":3,"L":{"t":"p","w":1,"h":1,"I":"%1"}}"#).is_err());
        assert!(WindowLayout::parse(r#"{"V":2,"L":{"t":"q","w":1,"h":1}}"#).is_err());
        assert!(WindowLayout::parse(r#"{"V":2,"L":{"t":"p","w":1,"h":1}}"#).is_err());
        assert!(WindowLayout::parse(r#"{"V":2,"L":{"t":"p","w":1,"h":1,"I":"1"}}"#).is_err());
    }

    #[test]
    fn parses_window_entries() {
        assert_eq!(
            WindowEntry::parse(r#"@1 0 1 *Z {"V":2} {"V":2} my #win"#),
            Some(WindowEntry {
                id: WindowId(1),
                index: 0,
                active: true,
                zoomed: true,
                layout: r#"{"V":2}"#.to_string(),
                visible_layout: r#"{"V":2}"#.to_string(),
                name: "my #win".to_string(),
            })
        );
        // A window that is not current and not last has no flags.
        let entry = WindowEntry::parse("@7 3 0  a b ").unwrap();
        assert_eq!(
            (entry.id, entry.index, entry.active),
            (WindowId(7), 3, false)
        );
        assert!(!entry.zoomed);
        assert_eq!(entry.name, "");
        assert_eq!(WindowEntry::parse("garbage"), None);
    }

    #[test]
    fn parses_versions() {
        let version = |major, minor| Some(TmuxVersion { major, minor });
        assert_eq!(TmuxVersion::parse("3.8"), version(3, 8));
        assert_eq!(TmuxVersion::parse("3.8a\r"), version(3, 8));
        assert_eq!(TmuxVersion::parse("next-3.9"), version(3, 9));
        assert_eq!(TmuxVersion::parse("3.10-rc2"), version(3, 10));
        assert_eq!(TmuxVersion::parse("openbsd-7.8"), None);
        assert_eq!(TmuxVersion::parse(""), None);
        assert!(TmuxVersion::parse("3.10").unwrap() > TmuxVersion::parse("3.8").unwrap());
        assert!(TmuxVersion::parse("3.7c").unwrap() < MINIMUM_VERSION);
        assert!(TmuxVersion::parse("4.0").unwrap() >= MINIMUM_VERSION);
    }

    #[test]
    fn quotes_arguments() {
        assert_eq!(quote_argument("plain"), "'plain'");
        assert_eq!(
            quote_argument("it's; #{x} $HOME \\"),
            "'it'\\''s; #{x} $HOME \\'"
        );
        assert_eq!(quote_argument("a\nkill-server\r\x1b"), "'akill-server'");
        assert_eq!(quote_name("100# done"), "'100## done'");
        assert_eq!(
            sanitize_command_line("  new-window\n kill-server \t"),
            "new-window kill-server"
        );
    }

    #[test]
    fn builds_send_keys_commands() {
        assert_eq!(
            send_keys_commands(PaneId(3), b"h\xc3\xa9\r\x1b[A"),
            vec!["send-keys -H -t %3 68 c3 a9 0d 1b 5b 41".to_string()]
        );
        let commands = send_keys_commands(PaneId(0), &[b'x'; SEND_KEYS_CHUNK_SIZE + 1]);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1], "send-keys -H -t %0 78");
        assert!(send_keys_commands(PaneId(0), b"").is_empty());
    }

    #[test]
    fn removes_screen_title_sequences() {
        let mut filter = TitleSequenceFilter::default();
        assert_eq!(&*filter.filter(b"plain text"), b"plain text");
        assert_eq!(
            &*filter.filter(b"a\x1bkzsh\x1b\\b\x1b[31mc\x1b]0;osc title\x07d"),
            b"ab\x1b[31mc\x1b]0;osc title\x07d"
        );

        // The sequence can be cut at each byte.
        let mut output = Vec::new();
        for chunk in [&b"x\x1b"[..], b"k", b"vi", b"m\x1b", b"\\y\x1b", b"[1mz"] {
            output.extend_from_slice(&filter.filter(chunk));
        }
        assert_eq!(output, b"xy\x1b[1mz");

        // A title without its end is closed by the next escape sequence.
        assert_eq!(&*filter.filter(b"\x1bktitle\x1b[2Jtext"), b"\x1b[2Jtext");
        assert_eq!(&*filter.filter(b"\x1b\x1bktitle\x1b\\."), b"\x1b.");
    }

    #[test]
    fn builds_color_reports() {
        assert_eq!(
            color_report_commands(PaneId(2), [0x12, 0xab, 0xff], [0, 1, 2]),
            [
                "refresh-client -r \"%2:\\033]10;rgb:1212/abab/ffff\\007\"".to_string(),
                "refresh-client -r \"%2:\\033]11;rgb:0000/0101/0202\\007\"".to_string(),
            ]
        );
    }

    #[test]
    fn builds_action_commands() {
        let line = |command: TmuxCommand| command.to_command_line();
        assert_eq!(
            line(TmuxCommand::SplitWindow {
                direction: SplitDirection::LeftRight,
                target: None
            }),
            "split-window -h"
        );
        assert_eq!(
            line(TmuxCommand::SplitWindow {
                direction: SplitDirection::TopBottom,
                target: Some(PaneId(7))
            }),
            "split-window -v -t %7"
        );
        assert_eq!(
            line(TmuxCommand::KillWindow {
                target: Some(WindowId(2))
            }),
            "kill-window -t @2"
        );
        assert_eq!(
            line(TmuxCommand::SelectWindowIndex(3)),
            "select-window -t :3"
        );
        assert_eq!(
            line(TmuxCommand::ResizePaneBy {
                direction: Direction::Left,
                cells: 5
            }),
            "resize-pane -L 5"
        );
        assert_eq!(
            line(TmuxCommand::ResizePaneTo {
                target: PaneId(1),
                columns: Some(80),
                rows: None
            }),
            "resize-pane -t %1 -x 80"
        );
        assert_eq!(
            line(TmuxCommand::JoinPane {
                source: PaneId(1),
                target: PaneId(2),
                direction: SplitDirection::TopBottom,
                before: true
            }),
            "join-pane -v -b -s %1 -t %2"
        );
        assert_eq!(
            line(TmuxCommand::RenameWindow {
                target: Some(WindowId(1)),
                name: "it's #1\nkill-server".to_string()
            }),
            "rename-window -t @1 'it'\\''s ##1kill-server'"
        );
        assert_eq!(
            line(TmuxCommand::MoveWindow {
                source: WindowId(3),
                target: WindowId(1),
                before: false
            }),
            "move-window -a -s @3 -t @1"
        );
    }

    // Recorded from tmux 3.6. Version 3.6 has no `bracket_paste_flag`, so that field is empty.
    const MAIN_SCREEN_STATE: &str =
        "2 7 0 7 0 4294967295 4294967295 1 0 0 0 1 0 0 0 0 0 0  40 8 1 8,16,24,32";
    const ALTERNATE_SCREEN_STATE: &str = "16 2 1 4 1 0 7 1 0 1 0 1 0 0 1 0 0 1 1 40 8 4 8,16,24,32";

    #[test]
    fn parses_pane_state() {
        let state = PaneState::parse(ALTERNATE_SCREEN_STATE).unwrap();
        assert_eq!((state.cursor_x, state.cursor_y), (16, 2));
        assert_eq!(
            (state.scroll_region_upper, state.scroll_region_lower),
            (1, 4)
        );
        assert!(state.alternate_on);
        assert_eq!((state.alternate_saved_x, state.alternate_saved_y), (0, 7));
        assert!(state.cursor_visible && state.application_cursor_keys && state.wrap);
        assert!(state.mouse_button && state.mouse_sgr && state.bracketed_paste);
        assert!(!state.mouse_standard && !state.mouse_all && !state.insert && !state.origin);
        assert_eq!((state.width, state.height, state.history_size), (40, 8, 4));
        assert_eq!(state.tab_stops, vec![8, 16, 24, 32]);

        let state = PaneState::parse(MAIN_SCREEN_STATE).unwrap();
        assert!(!state.alternate_on && !state.bracketed_paste);
        assert_eq!(state.history_size, 1);
        assert_eq!(PaneState::parse("1 2 3"), None);
    }

    fn lines(lines: &[&str]) -> Vec<Vec<u8>> {
        lines.iter().map(|line| line.as_bytes().to_vec()).collect()
    }

    #[test]
    fn restores_main_screen() {
        let mut snapshot = PaneSnapshot::default();
        snapshot.set_part(SnapshotPart::State, lines(&[MAIN_SCREEN_STATE]));
        snapshot.set_part(SnapshotPart::History, lines(&["old"]));
        snapshot.set_part(SnapshotPart::Screen, lines(&["\x1b[31mred", "$ "]));
        snapshot.set_part(SnapshotPart::SavedScreen, lines(&[""]));
        snapshot.set_part(SnapshotPart::Pending, lines(&[""]));

        assert_eq!(
            String::from_utf8(snapshot.restore_sequence()).unwrap(),
            "\x1bc\x1b[3g\x1b[1;9H\x1bH\x1b[1;17H\x1bH\x1b[1;25H\x1bH\x1b[1;33H\x1bH\x1b[Hold\x1b[0m\r\n\x1b[31mred\r\n$ \x1b[0m\x1b[8;3H"
        );
    }

    #[test]
    fn restores_alternate_screen() {
        let mut snapshot = PaneSnapshot::default();
        snapshot.set_part(SnapshotPart::State, lines(&[ALTERNATE_SCREEN_STATE]));
        snapshot.set_part(SnapshotPart::History, lines(&["old"]));
        snapshot.set_part(SnapshotPart::Screen, lines(&["joined"]));
        snapshot.set_part(SnapshotPart::SavedScreen, lines(&["main", "$ vim"]));
        snapshot.set_part(SnapshotPart::ScreenRows, lines(&["", "  alt"]));
        snapshot.set_part(SnapshotPart::Pending, lines(&["\\033[3"]));

        assert_eq!(
            String::from_utf8(snapshot.restore_sequence()).unwrap(),
            "\x1bc\x1b[3g\x1b[1;9H\x1bH\x1b[1;17H\x1bH\x1b[1;25H\x1bH\x1b[1;33H\x1bH\x1b[Hold\x1b[0m\r\nmain\r\n$ vim\x1b[0m\x1b[8;1H\x1b[?1049h\x1b[H\r\n  alt\x1b[0m\x1b[2;5r\x1b[?1h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[3;17H\x1b[3"
        );
    }

    #[test]
    fn restore_ignores_history_capture_when_there_is_no_history() {
        let mut snapshot = PaneSnapshot::default();
        snapshot.set_part(
            SnapshotPart::State,
            lines(&["0 0 0 7 0 0 0 1 0 0 0 1 0 0 0 0 0 0 0 40 8 0 "]),
        );
        snapshot.set_part(SnapshotPart::History, lines(&["$ "]));
        snapshot.set_part(SnapshotPart::Screen, lines(&["$ ", ""]));

        assert_eq!(
            String::from_utf8(snapshot.restore_sequence()).unwrap(),
            "\x1bc$ \r\n\x1b[0m\x1b[1;1H"
        );
    }

    #[test]
    fn snapshot_commands_gate_the_pane_output() {
        let commands = snapshot_commands(PaneId(4), 1000);
        assert_eq!(commands[0].1, "refresh-client -A '%4:continue'");
        assert_eq!(commands[1].1, "refresh-client -A '%4:off'");
        assert_eq!(commands.last().unwrap().1, "refresh-client -A '%4:on'");
        assert_eq!(commands[2].1, "capture-pane -p -e -J -t %4 -S -1000 -E -1");
        assert!(commands.iter().all(|(_, command)| !command.contains('\n')));
    }
}
