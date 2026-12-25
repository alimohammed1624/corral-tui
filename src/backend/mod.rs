//! One actor per connection. IDs are opaque and stable within their backend.
//! The UI starts run_with_palette with a watch receiver and queues List,
//! Subscribe and then Attach for each visible pane. Subscribe publishes an
//! authoritative Tree (including changes since List) and subsequent replacements.
//! For a successful Attach send Reset, zero or more Replay chunks, then Attached
//! before Live, or a full Grid, Attached and then patches. Never interleave
//! replay with live output. Created follows the Tree naming the destination.
//! The UI holds early input for that destination until Attached succeeds.
//! Visibility(id, None) releases input/size ownership but keeps receiving
//! output. Visibility(id, Some(size)) resumes a cached stream without replay
//! or implicit focus. Never resize or claim a hidden stream. Detach stops output.
//! Reconnect publishes Connected and a fresh Tree, and
//! invalidates attachments. On request channel closure, drain queued work
//! before ending the actor. Report failures through InputRejected, Error,
//! or the corresponding Created/Closed/Attached result. DeliveryProgress means
//! the worker advanced, not that the application consumed the input.
//!
//! Flow control is per exact pane incarnation. Always drain the shared
//! request channel promptly, even during connection setup, reconnect,
//! a stalled write or a slow control operation. Never await pane capacity
//! in the actor loop. Independently on each side (UI and adapter), hold at
//! most INPUT_REQUESTS and INPUT_BYTES of input per pane. Count Input, Paste,
//! AutomaticInput, Pointer and FocusReport. Adjacent pointer motion may be
//! replaced by its latest position, never across button transitions. Preserve
//! other input in order. The adapter emits InputBlocked on high/low crossings
//! (half of either limit / below a quarter of both), reserving headroom for
//! requests in flight. Refuse overflow explicitly with InputRejected.
//! Schedule controls independently of backlogged panes, preserving ordering
//! where the same target requires it. Never silently drop resize or control
//! requests. On stale, removal, exit, incarnation change or disconnect discard
//! affected queued input on both sides, notify of any loss and clear pressure.
//! Never retry ambiguous input. Only the UI can repair an interrupted paste
//! or held key/button, on the original incarnation after successful attachment.
pub const INPUT_REQUESTS: usize = 4096;
pub const INPUT_BYTES: usize = 4 * 1024 * 1024;
pub mod demo;
pub mod herdr;
mod inbox;
mod remote;
pub mod rex;
mod server;
#[path = "../../crates/ssh_stderr.rs"]
mod ssh_stderr;
pub use server::Address;

pub use crate::terminal::Palette;
use async_trait::async_trait;
use bitflags::bitflags;
use ratatui::style::Style;
use tokio::sync::mpsc::{Receiver, Sender};
/// Outer OSC 4/10/11/12 replies. Use borrow_and_update() on connect (and
/// reconnect), then changed() for late replies. Never hold a watch borrow
/// across an await. Palette::rgb(index) returns Option<[u8;3]> for indices
/// 0..=255, foreground 256, background 257 and cursor 258. None is unprobed.
/// An adapter supplying server colours must leave pane overrides intact.
pub type OuterPalette = tokio::sync::watch::Receiver<Palette>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Id {
    pub backend: String,
    pub local: String,
    /// Creation time and child PID when the backend can reuse a pane address.
    /// Part of equality, including for queued input and confirmation targets.
    pub incarnation: Option<(u64, Option<u32>)>,
    /// A desktop reference with no live terminal. Never queue input for it.
    pub exited: bool,
    /// A restore entry for a minimized Rex layer. Attach and Visibility
    /// only paint a local explanation and acknowledge with Attached. No
    /// terminal is opened. Explicit Focus starts the restore. Until then
    /// allow selection and navigation only. Never send typing, paste, split,
    /// close or rename to this ID. Input after Focus is held locally for
    /// the exact returned ID and discarded on failure. The containing
    /// window and session also cannot be closed until the layer is restored.
    pub restore: bool,
}
impl Id {
    pub fn new(backend: &str, local: impl ToString) -> Self {
        Self {
            backend: backend.into(),
            local: local.to_string(),
            incarnation: None,
            exited: false,
            restore: false,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Host {
    pub id: String,
    pub title: String,
    pub capabilities: Capabilities,
}
bitflags! {
    #[derive(Clone,Copy,Debug,Default,PartialEq)]
    pub struct Capabilities:u16 {
        const INPUT=1;
        const RESIZE=2;
        const CREATE_SESSION=4;
        const CREATE_TAB=8;
        const CLOSE_PANE=16;
        const CLOSE_TAB=32;
        const CLOSE_SESSION=64;
        const RENAME_TAB=128;
        const RENAME_SESSION=256;
        const RENAME_PANE=512;
        const SPLIT=1024;
        const FOCUS=2048;
        const DIVIDER=4096;
        const RECONNECT=8192;
    }
}
#[derive(Clone, Debug)]
pub struct Session {
    pub id: Id,
    pub title: String,
    pub tabs: Vec<Tab>,
}
#[derive(Clone, Debug)]
pub struct Tab {
    pub id: Id,
    pub title: String,
    pub root: Layout,
    pub focused: Option<Id>,
}
#[derive(Clone, Debug)]
pub enum Layout {
    Leaf(Pane),
    Split {
        id: Id,
        axis: Axis,
        /// First child's share in thousandths.
        ratio: u16,
        first: Box<Layout>,
        second: Box<Layout>,
    },
}
impl Layout {
    pub fn panes(&self) -> Vec<&Pane> {
        fn walk<'a>(node: &'a Layout, out: &mut Vec<&'a Pane>) {
            match node {
                Layout::Leaf(p) => out.push(p),
                Layout::Split { first, second, .. } => {
                    walk(first, out);
                    walk(second, out)
                }
            }
        }
        let mut panes = Vec::new();
        walk(self, &mut panes);
        panes
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Columns,
    Rows,
}
#[derive(Clone, Debug)]
pub struct Pane {
    pub id: Id,
    pub title: String,
    pub cwd: Option<String>,
    pub status: Agent,
    pub attention: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Agent {
    Working,
    Blocked,
    Idle,
    Done,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}
impl Size {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: cols.max(2),
            rows: rows.max(1),
            cell_width: 8,
            cell_height: 16,
        }
    }
}
#[derive(Clone, Debug)]
pub enum Target {
    Session(Id),
    Tab(Id),
    Pane(Id),
}
impl Target {
    /// An empty session is distinct from a missing target.
    pub fn terminals(&self, tree: &[Session]) -> Option<std::collections::HashSet<Id>> {
        let mut tabs = tree.iter().flat_map(|s| &s.tabs);
        let pane_ids = |t: &Tab| {
            t.root
                .panes()
                .into_iter()
                .map(|p| p.id.clone())
                .collect::<Vec<_>>()
        };
        match self {
            Self::Session(id) => Some(
                tree.iter()
                    .find(|s| &s.id == id)?
                    .tabs
                    .iter()
                    .flat_map(pane_ids)
                    .collect(),
            ),
            Self::Tab(id) => Some(pane_ids(tabs.find(|t| &t.id == id)?).into_iter().collect()),
            Self::Pane(id) => tabs
                .any(|t| t.root.panes().iter().any(|p| &p.id == id))
                .then(|| std::collections::HashSet::from([id.clone()])),
        }
    }
}
/// A creation with an explicit destination. Tokens are unique per UI run.
#[derive(Debug, Clone)]
pub enum Creation {
    Session,
    /// Session and source pane resolved in the ordered input stream.
    Tab(Id, Option<Id>),
    Split(Id, Axis),
}

#[derive(Debug)]
pub enum Request {
    List,
    Subscribe,
    Attach(Id, Size),
    /// None hides a cached stream. Some(size) supplies the current visible
    /// viewport, even when unchanged. Apply it like Resize for older servers
    /// without size control, or set the preferred size without taking ownership.
    /// The UI sends no duplicate Resize. If hiding generates a focus-out on
    /// the wire, coalesce it with any preceding FocusReport(id, false).
    Visibility(Id, Option<Size>),
    Detach(Id),
    Input(Id, Vec<u8>),
    /// A complete paste for backends that apply the program's mode at delivery.
    /// This is ordered with typing and must never be retried.
    Paste(Id, String),
    /// Mouse reports can be produced without selecting the pane.
    Pointer(Id, Vec<u8>),
    /// Generated by the VT emulator, never user activity.
    AutomaticInput(Id, Vec<u8>),
    /// Application focus reporting, distinct from explicit pane selection.
    /// UI sends once per transition when requested by the application. If
    /// Focus already reported focus-in on the wire, coalesce the duplicate.
    FocusReport(Id, bool),
    /// A foreground frame presented this agent turn. This is metadata only.
    Seen(Id, u64),
    Resize(Id, Size),
    /// Reply with exactly one Created outcome. A success follows the Tree
    /// containing the new pane. Each key and paste belongs to the latest
    /// creation until explicit navigation. The UI holds it for this exact
    /// destination through Created and Attached, even after focus moves.
    /// A failed creation discards its own input and reports the loss.
    Create(u64, Creation),
    /// Verify the complete set of namespaced pane IDs against a fresh server
    /// view at execution time. Reject a vanished target or mismatched membership.
    /// Always return Closed(token, result). The tree retiring the target
    /// can arrive on either side of the RPC result.
    Close {
        token: u64,
        target: Target,
        expected: std::collections::HashSet<Id>,
        /// Session named in the last-pane or last-tab confirmation.
        closing_session: Option<Id>,
        /// Version bound to the tree at prompt creation.
        version: Option<u64>,
    },
    /// Pane or session rename. Use RenameTab for a tab.
    Rename(Target, String),
    /// Bind a tab rename to at least one pane seen when the prompt opened.
    RenameTab(Id, String, std::collections::HashSet<Id>),
    /// Explicit user selection only, never implicit initial focus.
    Focus(Id),
    /// Pixel spans of visible split containers in a single rendered frame.
    /// Only for DividerMode::Pixels. This is layout information,
    /// never a request to resize, attach or claim a terminal.
    DividerSpans(Vec<(Id, u32)>),
    Divider(Id, u16),
    Reconnect,
}
impl Request {
    /// A pointer motion, including drag, never a press, release or wheel.
    pub fn is_motion(&self) -> bool {
        let Self::Pointer(_, data) = self else {
            return false;
        };
        let code = if let Some(sgr) = data.strip_prefix(b"\x1b[<") {
            sgr.split(|b| *b == b';')
                .next()
                .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u8>().ok())
        } else {
            data.strip_prefix(b"\x1b[M")
                .and_then(|s| s.first()?.checked_sub(32))
        };
        code.is_some_and(|c| c & 32 != 0)
    }
}
#[derive(Debug)]
pub enum Event {
    /// A command or part of a long write completed. May be coalesced.
    DeliveryProgress,
    /// Exactly once per pressure transition. True pauses this pane's input
    /// only. False resumes it. Stale/removal/disconnect imply a reset.
    InputBlocked(Id, bool),
    /// One or more inputs were refused or discarded. Report the loss,
    /// never retry. Reserved for overflow/failure, not normal throttling.
    InputRejected(Id, String),
    Connection(Connection),
    /// Counts of non-terminal desktop items a close would also remove, by
    /// namespaced close-target ID. Include totals for each tab and session
    /// (including items in desktop-only tabs). Send a complete map before
    /// TreeVersion/Tree. Omission means no such content in the next Tree.
    /// Verify desktop contents at close execution via the original version.
    DesktopContent(std::collections::HashMap<Id, usize>),
    /// Complete map for the next Tree. Closing a listed pane or tab will
    /// also remove its session. Name it in the prompt and cancel on change.
    ClosingSessions(std::collections::HashMap<Id, Id>),
    /// Version of the next Tree, before any ProgramExited notifications.
    TreeVersion(u64),
    /// Server-reported active pane for the next tree. Never an instruction to claim it.
    Preferred(Option<Id>),
    /// Outcome of Focus on an Id with restore=true. On success, sent
    /// immediately before the Tree replacing the placeholder with a real
    /// pane. Follow the new ID only if the old ID is still selected. A
    /// failed or refused restore instead emits exactly one Error for the
    /// request, including when the connection is interrupted. Never retry.
    Restoring(Id, Id),
    /// Immediately before the Tree that retires this incarnation. Only
    /// a confirmed program exit, never a kill, close or lost connection.
    ProgramExited(Id),
    Tree(Vec<Session>),
    /// Complete set of attached agent turns, ordered after their PTY output.
    AgentTurns(std::collections::HashMap<Id, u64>),
    /// Persistent backend-specific tree diagnostic. None signals recovery.
    TreeProblem(Option<String>),
    Terminal(Id, Output),
    /// Original creation token and the exact pane ID in the preceding Tree
    /// (or the empty session ID when the new session contains no panes).
    /// Return Err on failure, rejection or interruption, never guess by diff.
    Created(u64, Result<Id, String>),
    /// Correlate with the request even on refusal or interruption. A tree
    /// alone cannot distinguish a successful edit from a competing client.
    Closed(u64, Result<(), String>),
    /// Some(reason) freezes the last frame and prohibits all input. None
    /// resumes only after the replacement stream has delivered its paint.
    Stale(Id, Option<String>),
    /// After successfully writing an isolated Input of ESC[200~ (true)
    /// or ESC[201~ (false), acknowledge the marker in event order before
    /// any disconnect. Do not acknowledge rejected or failed writes.
    PasteBoundary(Id, bool),
    /// Exactly one outcome per Attach or Visibility(_, Some(_)), in order per
    /// pane, including cached reveals. Only Ok means input may be sent.
    /// Reset/Grid alone describe screen state and may also occur midstream.
    Attached(Id, Result<(), String>),
    /// In-order PTY size change. Keep the emulator independent of the viewport.
    Size(Id, Size),
    /// Per-target action overrides. DIVIDER is checked on Layout::Split.id
    /// only. Omit DIVIDER for a divider that cannot be changed independently.
    /// CLOSE_TAB and CLOSE_SESSION are absent on every affected pane (or
    /// empty session ID) if unknown desktop content prevents that close.
    Limits(std::collections::HashMap<Id, Capabilities>),
    Error(String),
}
#[derive(Clone, Debug)]
pub enum Connection {
    Connecting,
    Connected,
    Disconnected(String),
    Reconnecting,
}
#[derive(Debug)]
pub enum Output {
    Reset(Size),
    Replay(Vec<u8>),
    Live(Vec<u8>),
    Grid(Grid),
}
/// A full frame clears all cells first. Patch runs are horizontal, zero-based.
/// Include current cursor and modes with every frame. None hides the cursor.
#[derive(Debug)]
pub struct Grid {
    pub size: Size,
    pub full: bool,
    pub runs: Vec<Run>,
    pub cursor: Option<Cursor>,
    pub modes: Modes,
}
#[derive(Debug)]
pub struct Run {
    pub x: u16,
    pub y: u16,
    pub cells: Vec<Cell>,
}
#[derive(Clone, Debug, Default)]
pub struct Cell {
    /// One grapheme. Supply a blank cell for the second column of a wide glyph.
    pub text: String,
    pub style: Style,
}
#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub x: u16,
    pub y: u16,
    pub shape: Shape,
    pub blinking: bool,
}
#[derive(Clone, Copy, Debug)]
pub enum Shape {
    Default,
    Block,
    Underline,
    Bar,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Modes {
    pub application_cursor: bool,
    pub bracketed_paste: bool,
    pub focus: bool,
    pub alternate: bool,
    pub alternate_scroll: bool,
    pub mouse: Mouse,
    pub sgr_mouse: bool,
    pub utf8_mouse: bool,
    /// Kitty progressive enhancement bitmask (CSI > flags u).
    pub keyboard: u8,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Mouse {
    #[default]
    Off,
    Click,
    Drag,
    Motion,
}

/// Maximum Unicode scalar values after trimming whitespace, counted with
/// `label.trim().chars().count()`. None means no per-label limit.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenameLimits {
    pub session: Option<usize>,
    pub tab: Option<usize>,
    pub pane: Option<usize>,
}

/// Differences in how the server's VT interprets the same byte stream.
/// Defaults match herdr-core.
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalQuirks {
    /// When the cursor is on the bottom row and a single resize both
    /// narrows and grows the primary page, pull history into the new space
    /// before reflow. For 16 lines of 55 cells and a cursor at (5, 12),
    /// resizing 80×12 to 40×26 places the cursor at (5, 25) on Rex, or
    /// (5, 24) on herdr-core (one-based). Two separate resizes agree.
    pub pull_history_on_narrow_growth: bool,
    /// Rex clears the wrap immediately above the rows moved by IL, DL,
    /// SU, SD or a scrolling RI. For example, deleting row 2 keeps row 1
    /// separate from the former row 3 on reflow. Herdr-core preserves
    /// that wrap. Both preserve it on LF, IND, writes at column 1 and
    /// erasure of the continuation.
    pub break_wrap_above_scroll: bool,
    /// Rex clamps pinned images to the new right margin on resize. For
    /// example, a pin at column 38 in a 94-column grid moves to column 22
    /// when narrowed to 22. Herdr-core omits images from its replay, so
    /// keep their original columns in the live viewer and clip to the grid.
    pub clamp_image_columns: bool,
}

/// Shared layouts get one edit at release. Keep pointer movement local
/// so an idle pause or cancelled drag cannot modify another client's view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DividerMode {
    Live,
    Shared,
    Pixels,
}

#[async_trait]
pub trait Backend: Send + 'static {
    fn host(&self) -> Host;
    fn divider_mode(&self) -> DividerMode {
        DividerMode::Live
    }
    fn native_paste(&self) -> bool {
        false
    }
    fn rename_limits(&self) -> RenameLimits {
        RenameLimits::default()
    }
    fn terminal_quirks(&self) -> TerminalQuirks {
        TerminalQuirks::default()
    }
    /// Optional palette-aware entry point. Existing actors can ignore colours.
    async fn run_with_palette(
        self: Box<Self>,
        requests: Receiver<Request>,
        events: Sender<Event>,
        _palette: OuterPalette,
    ) -> anyhow::Result<()> {
        self.run(requests, events).await
    }
    async fn run(
        self: Box<Self>,
        requests: Receiver<Request>,
        events: Sender<Event>,
    ) -> anyhow::Result<()>;
}

pub fn adapter(connection: crate::config::Connection) -> Box<dyn Backend> {
    use crate::config::{Connection, Kind};
    let Connection {
        name,
        kind,
        address,
    } = connection;
    match kind {
        Kind::Herdr => Box::new(herdr::Herdr { name, address }),
        Kind::Rex => Box::new(rex::Rex { name, address }),
    }
}

/// Connect once and disconnect, without opening or resizing any terminal.
pub async fn check(connection: crate::config::Connection) -> anyhow::Result<()> {
    use crate::config::{Connection, Kind};
    use server::Driver;
    let Connection {
        name,
        kind,
        address,
    } = connection;
    let colors = server::Colors::new(None);
    let limit = std::time::Duration::from_secs(60);
    tokio::time::timeout(limit, async {
        match kind {
            Kind::Herdr => herdr::Herdr { name, address }.connect(colors).await,
            Kind::Rex => rex::Rex { name, address }.connect(colors).await,
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("Timed out"))??;
    Ok(())
}
