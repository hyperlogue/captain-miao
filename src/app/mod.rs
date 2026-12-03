//! The dashboard's state: `App`, the types it holds, and the operations on it
//! that are neither input, drawing, nor the event loop.
//!
//! `App` is one struct with every piece of dashboard-side state on it —
//! sessions, selection and sort, input mode and whichever overlay is open,
//! per-host backends and their connection state, window bindings, previews,
//! prefs, and the channels background work replies on. It is deliberately not
//! split by concern: the ordering rules between these fields are the hard part
//! (see `mark_dirty` below), and they are easier to keep right in one place
//! than to rediscover across several.
//!
//! The submodules are the seams that *are* worth having: `keys` (event →
//! [`Action`]), `run` (the loop that executes one), `draw` (the frame),
//! `keymap` (the remappable table), `format` and `picker` (presentation),
//! `bindings`, `hosts`, `prefs`, `logo`, `messages`.
//!
//! **The dashboard is a viewer.** It never writes another process's state file
//! and does no IPC of its own: it re-reads on a `notify` event and asks a
//! [`Backend`] for anything on a host. What it owns are the things no launcher
//! could know — which row is selected, which window shows which session, and
//! what the user has pinned, muted or marked.
//!
//! Two invariants in this file bite from elsewhere. Every mutation that changes
//! row order must call `mark_dirty` **after** it lands and with an explicit
//! [`Cursor`], because the anchor is read from the current rows. And every
//! window-binding change goes through the `App` methods rather than
//! `window_bindings` directly, since those re-anchor the cursor as well as
//! marking dirty.

mod agent_logos;
mod announcements;
mod bindings;
mod confirm;
mod dashboard_state;
mod diagnostics;
mod dir_edit;
mod draw;
mod format;
mod host_edit;
mod hosts;
mod keybind_log;
mod keymap;
mod keys;
mod launch;
mod launch_options;
mod logo;
mod messages;
mod notifications;
mod operations;
mod persistence;
mod picker;
mod port_forwards;
mod prefs;
mod render_backend;
mod restart;
mod run;
mod tasks;
mod upgrade_notices;
mod vcs_confirm;

/// The hosts panel's types stay reachable as `super::X` from every module
/// that already named them; the panel owns them, `mod.rs` no longer declares
/// them.
pub(in crate::app) use dir_edit::{DirEditFocus, DirEditState};
pub(in crate::app) use host_edit::{HostEditState, HostField, HostLogLine, HostRow};

pub use run::{read_dashboard_window_id, run};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::TableState;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::agent::{AgentKind, ResumeCandidate, SessionIndex};
use crate::state::{
    self, HostId, LauncherState, SessionFlags as HostSessionFlags, SessionKey, SessionStatus,
};
use crate::terminal::{Capabilities, SessionsLayout, TabId, TabInfo, TabTarget, WindowId};

use self::format::{
    contains_ci, format_coarse_age, format_relative_time, last_prompt_text, random_session_name,
};
use self::picker::{Picker, PickerItem};
use crate::backend::{Backend, BackendEvents, ConnState, KillOutcome, RemoteBackend, Transport};
use crate::config;

/// Whether remote (SSH) host support is compiled in — the `remote` cargo
/// feature, **off by default** because the feature is a work in progress
/// (`docs/remote-sessions.md`): the lifecycle is implemented but unverified
/// end-to-end against a real remote host, and restart/fork remain local-only.
///
/// A runtime const rather than `#[cfg]` scattered across the dashboard: the
/// remote code compiles in either configuration (so it stays type-checked and
/// tested), and this gate closes the only two doors that reach it — reading
/// `hosts.json` to build `Backend::Remote`s, and the `Space h` hosts editor.
/// With it false the dashboard is strictly local-only.
pub(super) const REMOTE_ENABLED: bool = cfg!(feature = "remote");

/// How long a `pending_focus_window` target may go unclaimed before
/// `reload_sessions` drops it. Generous — a slow launcher can take seconds to
/// write its first state file; the age-out only guards the pathological case
/// where the launcher dies first and a later, unrelated window reuses the id.
const PENDING_FOCUS_MAX_AGE: Duration = Duration::from_secs(30);

// =============================================================================
// Input mode
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
/// The screen accepting keys when no confirmation or announcement overlays it.
/// Only `Normal` goes through the remappable table; overlays preserve this mode
/// so closing one returns input to the same screen.
pub(super) enum InputMode {
    Normal,
    Search,
    Picker,
    Help,
    /// Modal popup for editing the icon + color of the selected session's
    /// directory. See `DirEditState`.
    DirEdit,
    /// Modal popup for managing remote hosts. See `HostEditState`.
    HostEdit,
    /// Scrollback of the footer's status messages. See `messages`.
    Messages,
    /// Preferences overlay. See `prefs`.
    Prefs,
}

#[derive(Debug, Clone, Copy, PartialEq)]
/// Which pane divider a mouse drag is currently moving.
pub(super) enum DragTarget {
    VerticalSplit,
    HorizontalSplit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
/// A per-session flag the *user* sets, as opposed to anything the launcher
/// reports. Dashboard-owned: no launcher knows or cares about these.
pub(super) enum SessionFlag {
    Pin,
    FollowUp,
}

#[derive(Debug)]
/// Work a key asked for, described rather than done.
///
/// `keys.rs` returns one of these; `run.rs` executes it. The split is what
/// keeps input dispatch pure enough to test by feeding keys to an `App`:
/// anything that spawns a window, reaches a host, or blocks lands here as data
/// instead of happening inside the handler.
pub(super) enum Action {
    FocusWindow(WindowId),
    NewSessionSplit {
        agent: AgentKind,
        cwd: String,
        /// Host to open on (local unless chosen with `Ctrl-h` in the picker).
        host: HostId,
        /// `Some(name)` launches into a fresh agent-created git worktree rather
        /// than in `cwd` itself (`Ctrl-g` in the picker); an empty name lets the
        /// agent generate one.
        worktree: Option<String>,
    },
    FetchTabsForMove(WindowId),
    MoveWindow(WindowId, TabTarget),
    /// Fetch `host`'s resumable list and open the resume picker on it. Scoped
    /// to one host (§9): the old cross-host union made every picker's scope
    /// implicit, and `Ctrl-h` inside the picker switches hosts explicitly.
    FetchResumeList {
        host: HostId,
    },
    /// Re-scope the *open* resume picker to another host — the `Ctrl-h` switch.
    /// A separate action from `FetchResumeList` so a failed switch can keep the
    /// picker open on its previous host instead of dismissing it.
    SwitchResumeHost {
        host: HostId,
    },
    ResumeSession {
        agent: AgentKind,
        cwd: String,
        session_id: String,
        fork: bool,
        /// Host the session lives on; resume opens it there (local, or the
        /// remote's pty pool).
        host: HostId,
    },
    KillSession {
        host: HostId,
        /// Opaque session identity; the owning host resolves it to a live pid
        /// at signal time, so a stale row can't make it kill a recycled pid.
        key: SessionKey,
        window_id: Option<WindowId>,
        /// The local pid `window_id` is running, when we can see one
        /// ([`App::window_process_pid`]) — waited on so the window closes after
        /// its process rather than on top of it.
        window_pid: Option<u32>,
    },
    /// Detach from a remote session: close its local `ssh attach` window but
    /// leave the pooled session running on the host (no kill). The binding is
    /// keyed by `(host, token=pool_session)`; the row stays and `Enter`
    /// re-attaches.
    DetachRemote {
        host: HostId,
        token: String,
        window_id: WindowId,
    },
    /// Switch to the `(host, cwd)` work tab, creating it if needed: local opens
    /// an in-process shell tab; a remote host opens an `ssh -t <target>` tab
    /// that cds into `cwd`. The tab is recorded in [`App::work_tabs`] so the
    /// next `w` on the same cwd switches back instead of spawning another.
    ValidateWorkdir {
        agent: AgentKind,
        host: HostId,
        cwd: String,
        worktree: Option<String>,
    },
    OpenShellTab {
        host: HostId,
        cwd: String,
    },
    /// Kill the existing agent process for one session and re-launch it with
    /// `--resume <session_id>` adjacent to the original window. Used to pick
    /// up out-of-process changes (e.g. agent binary upgrade, .envrc edits).
    RestartSession(RestartSpec),
    ConfigureCodex {
        host: HostId,
        config: cm_core::agents::codex::CodexConfig,
    },
    /// Restart every supplied session. The dashboard pre-filters this list to
    /// idle sessions only.
    RestartAll {
        sessions: Vec<RestartSpec>,
    },
    /// Copy the selected session's id to the system clipboard (via OSC 52).
    CopySessionId(String),
    /// Copy selected message text through the terminal clipboard protocol.
    CopyMessageSelection(String),
    /// Copy a configuration snippet from an upgrade notice.
    CopyUpgradeSnippet(String),
    /// Prepare and run push/pull against fresh checkout status in the background.
    VcsPrepare {
        host: HostId,
        cwd: String,
        push: bool,
    },
    /// Execute the exact push reviewed in the commit popup.
    VcsRun(vcs_confirm::PushConfirmation),
    /// Attach a local window to an already-running remote pool session (§5):
    /// spawn `ssh -t <host> miao-server attach <pool_session>` and bind it.
    AttachRemoteRunning {
        host: HostId,
        pool_session: String,
        /// Steal the session from the client currently attached to it. Only ever
        /// set behind an explicit confirmation — the pool is one client at a
        /// time, so attaching otherwise declines rather than kicking someone.
        force: bool,
    },
    /// Attach a local window to each `(host, pool_session)` in turn — the
    /// dashboard pre-filters the list to detached sessions nobody else holds,
    /// so every one of these is a plain, non-stealing attach.
    AttachAll {
        targets: Vec<(HostId, String)>,
    },
    /// Deploy this dashboard's server to `host` and restart its daemon, then
    /// resume everything the restart killed. Raised by `u` in the hosts panel,
    /// past both its gate and its confirm.
    UpgradeHost {
        host: HostId,
    },
    /// Allow a host's connection task to download a published `miao-server`.
    ///
    /// The only action that carries a reply channel, because it answers a
    /// question the *backend* asked rather than starting something the user
    /// did. Firing it sends `true`; **dropping it is a refusal**, which is what
    /// makes cancellation and quitting decline without a reply of their own.
    /// `handle_confirmation_key` returns this action only on `y` or Enter.
    GrantConsent(tokio::sync::oneshot::Sender<bool>),
}

/// Inputs needed to restart a single session: kill the old child, then launch
/// a new captain-miao launcher with `--resume <session_id>` next to the old
/// window. `agent` is captured so the restart targets the same backend the
/// session was originally launched under.
#[derive(Debug, Clone)]
pub(super) struct RestartSpec {
    pub(super) agent: AgentKind,
    /// Host the session lives on; the replacement opens there too, so a remote
    /// restart lands in that host's pool rather than silently moving the session
    /// to the laptop.
    pub(super) host: HostId,
    /// The session to tear down, named opaquely — its host resolves it to a pid
    /// at signal time. `None` for crash recovery, where nothing is left to kill.
    pub(super) key: SessionKey,
    /// The local window to close after relaunching, if the dashboard has one. A
    /// detached pooled session has none.
    pub(super) window_id: Option<WindowId>,
    /// The local pid `window_id` is running ([`App::window_process_pid`]), so
    /// the old window is closed after its process has gone rather than while it
    /// is still there. Unused when `kill_old` is false — nothing is signalled,
    /// so there is nothing to wait for.
    pub(super) window_pid: Option<u32>,
    pub(super) cwd: String,
    pub(super) session_id: String,
    /// Status flags to re-apply once the relaunched session appears under its
    /// new launcher pid. Default (all-false) means nothing to carry over.
    pub(super) flags: SessionFlags,
    /// Whether restart should terminate the old `child_pid` and close
    /// `window_id` after relaunching. True for user-initiated restarts (the
    /// session is live, so the old child must be torn down). False for the
    /// crash-recovery path: the launcher_pid is already known dead, so the
    /// child_pid is gone too and may have been recycled by an unrelated
    /// process — and a relaunched kitty reissues small window ids that can
    /// collide with a live unrelated window. Signaling/closing in that case
    /// would kill a recycled pid and shut an innocent window.
    pub(super) kill_old: bool,
}

impl Action {
    /// Stable variant name used as the action column in `keybinds.log`.
    /// Hand-rolled so frequency analysis (`cut -f6 | sort | uniq -c`) gets
    /// clean values that don't change with `Debug` formatting tweaks.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Action::ValidateWorkdir { .. } => "ValidateWorkdir",
            Action::FocusWindow(_) => "FocusWindow",
            Action::NewSessionSplit { .. } => "NewSessionSplit",
            Action::FetchTabsForMove(_) => "FetchTabsForMove",
            Action::MoveWindow(_, _) => "MoveWindow",
            Action::FetchResumeList { .. } => "FetchResumeList",
            Action::SwitchResumeHost { .. } => "SwitchResumeHost",
            Action::ResumeSession { .. } => "ResumeSession",
            Action::KillSession { .. } => "KillSession",
            Action::DetachRemote { .. } => "DetachRemote",
            Action::OpenShellTab { .. } => "OpenShellTab",
            Action::RestartSession(_) => "RestartSession",
            Action::ConfigureCodex { .. } => "ConfigureCodex",
            Action::RestartAll { .. } => "RestartAll",
            Action::CopySessionId(_) => "CopySessionId",
            Action::CopyMessageSelection(_) => "CopyMessageSelection",
            Action::CopyUpgradeSnippet(_) => "CopyUpgradeSnippet",
            Action::AttachRemoteRunning { .. } => "AttachRemoteRunning",
            Action::AttachAll { .. } => "AttachAll",
            Action::UpgradeHost { .. } => "UpgradeHost",
            Action::GrantConsent(_) => "GrantConsent",
            Action::VcsPrepare { .. } => "VcsPrepare",
            Action::VcsRun(_) => "VcsRun",
        }
    }
}

/// An armed worktree request inside the workdir picker.
///
/// The name is edited **in place** rather than in a second popup: the workdir
/// picker *is* `self.picker`, so a sub-picker would have to stash and restore
/// it, and a modal that hides the path list to ask for a name would take the
/// two decisions apart when they're made together. Instead `naming` moves the
/// keyboard onto this field and back, leaving the path input's text, filter and
/// highlight untouched the whole time.
#[derive(Debug, Default)]
pub(crate) struct WorktreeArm {
    /// Worktree name; empty means "let the agent generate one". Passed through
    /// verbatim, so a `#1234` PR reference reaches the agent intact.
    pub(crate) name: self::picker::TextInput,
    /// While set, picker keys edit [`Self::name`] instead of the path.
    pub(crate) naming: bool,
}

impl WorktreeArm {
    /// The name as the launch should carry it, trimmed. Empty ⇒ agent-generated.
    fn requested_name(&self) -> String {
        self.name.text().trim().to_string()
    }
}

/// Interpretation of the current picker's submission. Holds the raw list the
/// picker items were built from so the picker's `Submit(idx)` event can be
/// mapped back to a concrete `Action`.
#[derive(Debug)]
pub(super) enum PickerKind {
    /// Move `window_id` into one of `tabs` — or into a new tab if the user
    /// picks the trailing "[New Tab]" synthetic entry.
    MoveTab {
        window_id: WindowId,
        tabs: Vec<TabInfo>,
    },
    /// Resume one of `host`'s dormant sessions. Ctrl-o selects the agent filter
    /// and host; Ctrl-h still cycles hosts. Scope stays visible above the list.
    Resume {
        host: HostId,
        /// None means All. Keep the full inventory so All can restore it and
        /// picker indices continue to identify the original candidates.
        agent_filter: Option<AgentKind>,
        candidates: Vec<ResumeCandidate>,
    },
    /// Launch a new session. The picker shows recent cwds and also accepts
    /// a free-form path; Tab completes against the filesystem. `agent` is the
    /// backend this launch will use — seeded from the focused row or default and
    /// overridable with `Ctrl-o`'s selector or `Ctrl-t` (per-launch only).
    Workdir {
        agent: AgentKind,
        /// Host this launch will open on — seeded from the focused row or
        /// default, chosen via `Ctrl-o` or cycled with `Ctrl-h` (per-launch only).
        /// A remote host opens the session in its pty pool and attaches over ssh (§8).
        host: HostId,
        /// Focused directory captured on open. Offer it on its own host even
        /// before recents arrive or when the host has never recorded it.
        session_dir: Option<(HostId, String)>,
        /// `Some` to launch into a fresh git worktree instead of the cwd
        /// itself, armed in-picker with `Ctrl-g` (per-launch only, never
        /// persisted — unlike the agent and host defaults, isolation is a
        /// property of the *task* you're starting, not a standing preference).
        ///
        /// Always `None` for an agent that can't do it
        /// (`AgentCapabilities::worktrees`); a `Ctrl-t` onto such an agent
        /// clears it rather than carrying a request that would be silently
        /// dropped at launch.
        worktree: Option<WorktreeArm>,
        /// The workdir the cursor wants to be on, in the host-canonical `~`
        /// form. Seeded from the focused row's cwd on open and re-pinned by
        /// cursor movement ([`App::repin_workdir_from_cursor`]), never by typing,
        /// which only re-ranks a list `Ctrl-h` is about to clear anyway.
        ///
        /// It deliberately survives a host switch *unresolved*: a dir the new
        /// host doesn't have leaves the cursor at the top without disturbing
        /// the pin, so cycling on through to a host that does have it lands
        /// back on it. Anything narrower would make an intermediate host the
        /// user only passed through silently rewrite the choice.
        pinned: Option<String>,
    },
    /// Set the persistent default backend for new sessions (Preferences).
    DefaultAgent,
    /// Pick an emoji to drop into the directory-mark editor's icon field.
    /// Opened with `Ctrl-E` from `Space i`; submit/cancel return to the editor
    /// (which stays live in `self.dir_edit`) rather than the normal view.
    Emoji,
    /// The same picker, opened from the hosts panel's Icon field; submit/cancel
    /// return to the panel.
    HostEmoji,
}

#[derive(Debug)]
/// The picker currently open, and what it is picking. `Some` exactly while
/// `input_mode == Picker`.
pub(super) struct ActivePicker {
    pub(in crate::app) picker: Picker,
    pub(in crate::app) kind: PickerKind,
}

/// One host's resumable list, delivered back to the run loop from the
/// background fetch that [`App::start_resume_load`] kicked off.
#[derive(Debug)]
pub(super) struct ResumeLoad {
    /// The `App::resume_seq` value the request was issued under. A reply whose
    /// seq is no longer current belongs to a host the user has already switched
    /// away from and is dropped — otherwise a slow host's answer would land on
    /// top of a fast one the user is already reading.
    pub(super) seq: u64,
    /// Whether the request re-scoped an already-open picker (`Ctrl-h`) rather
    /// than opening one. Decides what an *empty* answer does: a fresh open
    /// closes the popup and reports on the status line (there is nothing to act
    /// on, and the popup only ever existed to hold the pending list), while a
    /// switch keeps it open on the error so the user can try another host
    /// instead of being dumped back to the table.
    pub(super) reseed: bool,
    pub(super) host: HostId,
    pub(super) candidates: Vec<ResumeCandidate>,
    pub(super) errors: Vec<String>,
    /// A server cache preview precedes the fresh response for the same request.
    pub(super) cached: bool,
    pub(super) source: Option<ResumeSource>,
}

#[derive(Debug, Clone)]
pub(super) enum ResumeSource {
    Local(std::sync::Weak<cm_core::resume::Inventory>),
    Remote(std::sync::Weak<crate::backend::RemoteBackend>),
}

/// Why a session was killed, which is what decides whether its outcome is worth
/// saying out loud once it lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KillOrigin {
    /// The user pressed `X`. They are owed an answer, including the one that
    /// arrives a round trip after the row already left.
    Asked,
    /// The window-close policy (`[remote] on_window_close`). Silent by design —
    /// see `run::close_reported_sessions`, whose doc explains why: the queue is
    /// filled from a report that can only ever race the session's own end, and
    /// there is nothing the user could do about a failure anyway. A row coming
    /// back is its own report.
    WindowClosed,
}

/// What became of a kill the dashboard sent, delivered back to the run loop from
/// the background round trip [`run::start_kill`] kicked off.
///
/// [`run::start_kill`]: super::app::run
#[derive(Debug)]
pub(super) struct KillResult {
    pub(super) host: HostId,
    pub(super) key: state::SessionKey,
    pub(super) outcome: KillOutcome,
    pub(super) origin: KillOrigin,
    pub(super) window: Option<KillWindow>,
}

#[derive(Debug, Clone)]
pub(super) struct KillWindow {
    pub(super) id: WindowId,
    pub(super) pid: Option<u32>,
    pub(super) binding_token: Option<String>,
    pub(super) attach_id: Option<String>,
}

/// Persisted dashboard preferences and local pin ordering.
/// A file written before mute was removed still carries a `muted` list; serde
/// drops it as an unknown field, which is exactly the wanted migration.
#[derive(Debug, Default, Serialize, Deserialize)]
struct DashboardOverrides {
    /// Dashboard version last used past any startup announcements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_dashboard_version: Option<String>,
    /// Presentation order only. Legacy pin flags are imported by cm-core;
    /// their former array still supplies the initial local ordering.
    #[serde(default, alias = "pinned")]
    pin_order: Vec<u32>,
    /// Whether the OS-sleep inhibitor is enabled. `None` for overrides
    /// files written before this field existed; the dashboard keeps its
    /// compiled-in default in that case.
    #[serde(default)]
    prevent_sleep: Option<bool>,
    /// Persisted default backend for new sessions, stored as the CLI
    /// subcommand (`"claude"` / `"codex"`). `None` for overrides written
    /// before this field existed; the `[launcher] default_agent` config value
    /// is kept in that case.
    #[serde(default)]
    default_agent: Option<String>,
    /// Persisted session layout, stored as its label (`"stacked"` /
    /// `"per-tab"`). `None` for overrides written before this field existed; the
    /// `[terminal] sessions_layout` config value is kept in that case.
    #[serde(default)]
    sessions_layout: Option<String>,
    /// Read-only migration input; host order now owns the default.
    #[serde(default, skip_serializing)]
    default_host: Option<String>,
    #[serde(default, skip_serializing_if = "prefs::PrefsOverrides::is_empty")]
    prefs: prefs::PrefsOverrides,
}

/// One row of the dashboard's session snapshot — everything `restart_one`
/// needs to relaunch a session whose launcher process is no longer alive.
/// Only sessions that already have a window id and a live session id are
/// snapshotted; everything else is unrestartable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct SessionSnapshotEntry {
    /// Backend the original session ran under. Defaulted to Claude so
    /// snapshots written before this field existed still parse.
    #[serde(default)]
    pub agent: AgentKind,
    pub launcher_pid: u32,
    pub child_pid: u32,
    pub window_id: WindowId,
    pub cwd: String,
    pub session_id: String,
    /// Status flags (pinned / follow-up) the session carried at
    /// snapshot time, so a crash-recovery restart can re-adopt them. Defaulted
    /// for snapshots written before this field existed.
    #[serde(default)]
    pub flags: SessionFlags,
}

/// On-disk override of the (icon, color) pair for a directory. Persisted in
/// `directory-marks.json`; absent paths fall back to a deterministic default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DirectoryMark {
    pub icon: String,
    pub color: String,
}

/// On-disk wrapper for `directory_marks`. Kept as a versioned envelope so
/// future fields (e.g. an explicit format version) can be added without
/// breaking users' saved data.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct DirectoryMarks {
    #[serde(default)]
    pub marks: HashMap<String, DirectoryMark>,
}

/// What the table cursor does across a mutation that changes a **sort key**.
///
/// The session list is filtered and sorted, and the selection is an index into
/// that projection — so pinning, muting, a status flip, an attach or a detach
/// all move rows past a cursor that cannot feel it. Every such mutation goes
/// through [`App::mark_dirty`], which takes one of these; there is no default,
/// because all four are genuinely in use and picking one silently is how the
/// cursor ends up on a session the user never chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Cursor {
    /// Stay on the session the cursor is on, wherever the re-sort moves it.
    /// The common case, and what a user means by "I was looking at this one".
    FollowSession,
    /// Move to a specific session, identified **before** the mutation. Clearing
    /// a follow-up bell uses this to advance to the next triage target: the row
    /// being cleared is exactly the one you're done with.
    Follow(FlagKey),
    /// Leave the index alone (clamped) and let whatever re-sorts into it come
    /// to the cursor. Muting wants this — you're working down a list, so the
    /// next row should arrive under your finger. It is also the honest answer
    /// when a mutation invalidates the caches for *rendering* reasons without
    /// reordering anything.
    HoldIndex,
    /// Back to the top, because the list is now a different list (search).
    Top,
}

/// The live identity of a `(host, cwd)` work tab: the tab captain-miao spawned
/// plus the id of the window it created inside it. The window id pins the tab's
/// identity beyond its recycled-prone id + title — zellij pane ids never recycle,
/// so a matching window inside the tab proves it's the same tab, not an impostor
/// that inherited a closed tab's number. `None` for entries seeded from a
/// pre-window-id `work-tabs.json` (they fall back to id + title validation).
#[derive(Debug, Clone)]
pub(super) struct WorkTab {
    pub tab_id: TabId,
    pub window_id: Option<WindowId>,
}

impl WorkTab {
    pub(super) fn is_live(&self, tabs: &[crate::terminal::Tab], title: &str) -> bool {
        tabs.iter().any(|tab| {
            tab.id == self.tab_id
                && tab.title == title
                && self
                    .window_id
                    .as_ref()
                    .is_none_or(|window| tab.windows.contains(window))
        })
    }
}

/// One persisted work-tab binding — the `(host, cwd) → tab` mapping `w` records.
/// Serialized as a flat list because a `(HostId, String)` map key can't be a
/// JSON object key. See [`App::work_tabs`] and `work_tabs_path`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WorkTabEntry {
    pub host: String,
    pub cwd: String,
    pub tab_id: TabId,
    /// Absent in work-tabs.json written before the window id joined the
    /// identity; such entries deserialize with `None` and keep working under
    /// the legacy id + title validation.
    #[serde(default)]
    pub window_id: Option<WindowId>,
}

/// One session an upgrade will kill, recorded so it can be brought back on the
/// other side of the restart.
///
/// A resume, not a re-launch: the agent's transcript on the host outlives the
/// pool session dying, so the restored row continues the same conversation. The
/// `SessionKey`, the pid and the pool name are all newly minted — only
/// `session_id` crosses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RestoreSpec {
    pub(super) agent: AgentKind,
    /// Host-canonical (`~`-collapsed), exactly as it arrived and exactly as
    /// [`OpenSpec`](cm_core::backend::OpenSpec) wants it back.
    pub(super) cwd: String,
    pub(super) session_id: String,
}

/// The outcome of one host's upgrade, delivered back to the run loop from the
/// background ssh that performed it.
#[derive(Debug)]
pub(super) struct UpgradeReport {
    pub(super) host: HostId,
    /// `None` on success. On failure this is what the host said, and the host
    /// comes back up on whatever it was already running.
    pub(super) error: Option<String>,
}

/// What one host's backend is built *from*, and the unit the reconcile in
/// [`App::reconcile_backends_from`] matches on: two equal identities dial the
/// same daemon the same way, so a live backend built from one can be carried
/// across a hosts-panel edit with its task, its mirror and its rows untouched.
///
/// Only hosts that are actually dialled have one ([`App::dialled_identities`]),
/// which is why there is no `disabled` field: a suspended host is *absent* from
/// the list rather than present-and-off, so suspending it reads as a removal and
/// un-suspending as an addition — which is exactly what each has to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct ConnIdentity {
    /// The panel label, which becomes this host's `HostId`.
    label: String,
    target: HostTarget,
}

/// The transport half of a [`ConnIdentity`], with everything an argv is
/// assembled from *inside* the variant that assembles one.
///
/// Connection options and the clipboard bridge require `setup_ssh` to run
/// again. User forwarding rules live outside this identity: their manager
/// applies changes over the existing master without replacing the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum HostTarget {
    /// A daemon socket on *this* machine: a manually-forwarded socket, or the
    /// local daemon under pooled-localhost. See [`Transport::LocalSocket`].
    Socket(String),
    /// An ssh target the dashboard forwards the server socket over.
    Ssh {
        target: String,
        /// Connection arguments after legacy forwarding options are migrated.
        options: Vec<String>,
        clipboard: bool,
        tower: bool,
    },
}

/// Supervision for the clipboard bridge's server child (`miao clipboard serve`).
///
/// The same shape as the ssh tunnel child: a `kill_on_drop` process the dashboard
/// holds for as long as it wants the resource. It runs only while some host is
/// actually offered the clipboard, so a user who never enables it never has a
/// second process — and toggling the last host off stops it, which is the
/// direction that matters.
///
/// Two mechanisms tie the child's life to ours, and the split is deliberate:
/// `kill_on_drop` covers an orderly drop, and the **stdin pipe** covers everything
/// else. The child reads that pipe and exits when the kernel closes our end, so a
/// SIGKILL'd dashboard — which never gets to run any cleanup — still takes the
/// server with it. Which is why `child.stdin` is deliberately left in place and
/// `Child::wait` is never called on it: `wait` closes stdin, so it would tell a
/// perfectly healthy child that we had died. Only `try_wait` is used.
#[derive(Default)]
pub(super) struct ClipboardSupervisor {
    child: Option<tokio::process::Child>,
    /// Whether any host wants it, remembered so the per-tick [`Self::poll`] needs
    /// no re-read of `hosts.json`.
    wanted: bool,
    /// Earliest next spawn attempt after a failure.
    retry_at: Option<Instant>,
    backoff: Duration,
}

/// Retry bounds for a clipboard server that won't start or won't stay up,
/// mirroring the connection task's. It retries indefinitely at the cap for the
/// same reason that one does: the cause is usually transient, and the alternative
/// is a feature that silently stays dead until the dashboard is restarted.
const CLIPBOARD_RETRY_INITIAL: Duration = Duration::from_millis(500);
const CLIPBOARD_RETRY_MAX: Duration = Duration::from_secs(30);

impl ClipboardSupervisor {
    /// Called when the host list changes.
    pub(super) fn set_wanted(&mut self, wanted: bool) {
        self.wanted = wanted;
        self.poll();
    }

    /// Called every run-loop iteration: notices a child that died and respawns
    /// it. One non-blocking `waitpid` when the server is wanted, nothing at all
    /// when it isn't.
    pub(super) fn poll(&mut self) {
        if !self.wanted {
            if self.child.take().is_some() {
                tracing::info!("no host is offered the clipboard; stopping the server");
            }
            self.retry_at = None;
            self.backoff = Duration::ZERO;
            return;
        }
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => {
                    // Exit 0 is the child finding a live server already on the
                    // socket and standing down. Either way we respawn on the
                    // backoff, and either way that spawn will stand down too — so
                    // the loop is bounded by the cap, not by us being clever.
                    tracing::warn!(%status, "clipboard server exited; respawning");
                    self.child = None;
                    self.back_off();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not check on the clipboard server");
                    return;
                }
            }
        }
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        match spawn_clipboard_server() {
            Ok(child) => {
                tracing::info!(pid = child.id(), "clipboard server started");
                self.child = Some(child);
                self.retry_at = None;
                self.backoff = Duration::ZERO;
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not start the clipboard server");
                self.back_off();
            }
        }
    }

    fn back_off(&mut self) {
        self.backoff = if self.backoff.is_zero() {
            CLIPBOARD_RETRY_INITIAL
        } else {
            (self.backoff * 2).min(CLIPBOARD_RETRY_MAX)
        };
        self.retry_at = Some(Instant::now() + self.backoff);
    }
}

/// Under test this executable is the libtest harness, which would read
/// `clipboard serve` as test filters and rerun every matching test, each
/// spawning its own server again.
#[cfg(test)]
fn spawn_clipboard_server() -> std::io::Result<tokio::process::Child> {
    Err(std::io::Error::other(
        "tests never re-execute the test harness as a clipboard server",
    ))
}

/// Spawn `miao clipboard serve` — this same binary, so there is nothing to
/// install or find.
#[cfg(not(test))]
fn spawn_clipboard_server() -> std::io::Result<tokio::process::Child> {
    let exe = std::env::current_exe()?;
    // Truncated on every spawn, exactly like the ssh-forward log: this file is
    // the child's only channel out, and one that only grew would accumulate a
    // year of pastes for the sake of the last one.
    let log_dir = state::state_dir().join("logs");
    let _ = state::create_dir_all_private(&log_dir);
    let stderr = std::fs::File::create(log_dir.join("clipboard-serve.log"))
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null());
    tokio::process::Command::new(exe)
        .args(["clipboard", "serve"])
        // The pipe *is* the parent-death signal — see [`ClipboardSupervisor`].
        .stdin(std::process::Stdio::piped())
        // Must never touch the TUI's terminal; the alt-screen owns it.
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
}

/// The remote hosts, counted by how usable each one is — see
/// [`App::remote_host_tally`]. Separate numbers rather than one "unhealthy"
/// count because the header colors them apart: a host that is *failing* (a
/// diagnosis waiting in the hosts panel) is a different call to action than one
/// merely re-dialing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct HostTally {
    pub(super) good: usize,
    pub(super) error: usize,
    pub(super) down: usize,
    /// Hosts still dialing — deliberately *not* folded into `down`, and the one
    /// bucket the header prints no number for. A number appearing beside the
    /// cloud reads as a problem, and a host mid-handshake isn't one yet; it
    /// blinks the cloud instead (`draw::host_tally_spans`).
    pub(super) connecting: usize,
}

impl HostTally {
    /// No remote hosts configured at all (every bucket empty).
    pub(super) fn is_empty(&self) -> bool {
        self.good == 0 && self.error == 0 && self.down == 0 && self.connecting == 0
    }
}

/// One checkout's version-control answer, plus whether a probe is out.
#[derive(Debug, Default)]
pub(super) struct VcsSlot {
    pub(super) remote_asked: Option<Instant>,
    pub(super) view: VcsView,
    pub(super) asked: Option<Instant>,
    pub(super) inflight: bool,
}

/// What the detail panel draws for one checkout.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) enum VcsView {
    #[default]
    Loading,
    Snapshot(cm_core::vcs::VcsSnapshot),
    /// The host did not answer. An old server, or a remote that is down.
    Unavailable,
}

/// Captured operations awaiting a decision. Panel operations retain their host
/// and rule identity, rather than resolving whichever row is selected later.
#[derive(Debug)]
pub(super) enum ConfirmAction {
    Run(Action),
    RemoveHost(HostId),
    ResetPreferences,
    DeleteForward {
        host: HostId,
        rule: crate::ssh_forward::Rule,
    },
}

/// Cached Tab-completion list for the workdir picker. Stored per-App so
/// repeated Tabs can cycle through the same options without re-reading the
/// parent directory (the current text after a completion ends with `/`, which
/// would otherwise switch the parent).
#[derive(Debug)]
pub(super) struct WorkdirCompletion {
    pub matches: Vec<String>,
    pub index: usize,
}

// =============================================================================
// App
// =============================================================================

/// Every piece of dashboard-side state, on one struct.
///
/// Deliberately not split by concern: the ordering rules *between* these fields
/// are the hard part — see `mark_dirty` on invalidating the sort after a
/// mutation, and `record_window_binding` and friends on why bindings are never
/// written directly — and those are easier to keep right in one place than to
/// rediscover across several. The module doc has the rest.
pub(super) struct App {
    pub(super) sessions: Vec<LauncherState>,
    pub(in crate::app) launches: launch::Launches,
    /// Last rendered order, shared with mouse hit-testing.
    pub(in crate::app) table_rows: Vec<launch::TableRow>,
    /// Selection indexes real sessions. A selected launch takes precedence,
    /// retaining this index as a fallback if that launch fails.
    /// The scroll offset indexes `table_rows`, including pending launches.
    pub(super) table_state: TableState,
    pub(super) should_quit: bool,
    pub(super) home_dir: String,
    /// Latest outcome, also used by restart recovery. Presentation lives in notifications.
    pub(super) status_msg: Option<String>,
    pub(super) status_is_error: bool,
    operations: operations::Operations,
    persistence: Option<persistence::Persistence>,
    launch_notices: HashMap<String, notifications::NotificationId>,
    pending_flags: HashMap<FlagKey, HostSessionFlags>,
    pending_actions: std::collections::VecDeque<Action>,
    restart_ready: std::collections::VecDeque<restart::Opened>,
    pub(in crate::app) notifications: notifications::Notifications,
    /// Notification history, capped and memory-only.
    pub(super) messages: messages::MessageLog,
    /// Active message-log popup. `Some` iff `input_mode == InputMode::Messages`.
    pub(super) message_view: Option<messages::MessageLogView>,
    pub(in crate::app) upgrade_notices: Option<upgrade_notices::UpgradeNotices>,
    pub(in crate::app) dashboard_state: dashboard_state::DashboardState,
    pub(super) input_mode: InputMode,
    /// The Search-mode (`/`) text buffer: a cursor-aware input with readline
    /// editing, shared with the pickers. Only meaningful while `input_mode ==
    /// Search`. `pub(in crate::app)` to match `TextInput`'s visibility.
    pub(in crate::app) search_input: self::picker::TextInput,
    pub(super) search_filter: Option<String>,
    pub(super) pending_g: bool,
    /// Pending leader/prefix chord: `Some` after a prefix key (e.g. `Space`)
    /// is pressed in Normal mode, cleared by the next keypress. The following
    /// key either completes a two-chord binding or is swallowed. See
    /// `handle_normal_key`.
    /// Chords of a multi-key binding typed so far. Empty when no prefix is pending.
    pub(super) pending_prefix: Vec<keymap::Chord>,
    /// Configurable Normal-mode keymap, built once from `[keybinds]` config.
    pub(super) keymap: keymap::Keymap,
    pub(super) help_scroll: usize,
    pub(super) help_rows: usize,
    /// The backend's `Capabilities`, read once at startup (it's a process-wide
    /// constant) — every consumer reads this cache, never
    /// `terminal::get().capabilities()` again. `move_to_tab` gates the `t`
    /// command and hides its help/footer hint; `window_stacking` decides
    /// whether a session spawn anchors next to a window or gets its own tab;
    /// `capture` gates the preview fetch and its auto-refresh timer.
    pub(super) capabilities: Capabilities,
    /// Backend used when starting a new session (`o` / `O`). First enabled
    /// agent in the prefs list.
    pub(super) new_session_agent: AgentKind,
    /// How new sessions are arranged (`resolve_spawn_target`): the shared
    /// `miao:sessions` tab (Stacked) or one tab per session (Per-tab). Seeded
    /// from `[terminal] sessions_layout`, overridable from Preferences. A
    /// spawn-time policy only — existing sessions migrate via `Space e`/`Space E`.
    pub(super) sessions_layout: SessionsLayout,
    pub(super) preview_text: Option<String>,
    /// Parsed `preview_text` cached so repeated redraws (e.g. an active
    /// session's churn) skip the ANSI parse. Cleared by `set_preview_text`
    /// every time the raw text is replaced.
    pub(super) preview_lines: Option<Vec<ratatui::text::Line<'static>>>,
    /// Widest cached preview line, in display cells. Measured once when
    /// `preview_lines` is filled so `draw_preview` doesn't unicode-width-scan
    /// the whole (~2000 line) cache every frame. Reset to 0 alongside the cache
    /// in `set_preview_text`; the placeholder branch computes its width inline.
    pub(super) preview_max_width: usize,
    pub(super) preview_window_id: Option<WindowId>,
    pub(super) preview_dirty_since: Option<Instant>,
    pub(super) preview_scroll: usize,
    /// Horizontal scroll for the preview panel, in cells. Useful when the
    /// previewed session's terminal is wider than the dashboard view.
    pub(super) preview_h_scroll: u16,
    /// Whether the dashboard's terminal window has focus, tracked via the
    /// terminal's focus-reporting events. Starts true: the dashboard launches
    /// into the foreground window, and a terminal without focus reporting
    /// never sends either event, so the auto-refresh still works there.
    pub(super) focused: bool,
    /// When the last preview fetch was *attempted* (success or failure) —
    /// the base for the periodic auto-refresh timer. Attempt-time rather
    /// than success-time so a window whose `get_text` fails is retried once
    /// per interval, not once per debounce window.
    pub(super) preview_fetched_at: Option<Instant>,
    /// When the displayed preview content last actually changed (successful
    /// fetches only — kept by `set_preview_text`). Drives the "updated Ns
    /// ago" staleness label; tracking success rather than attempt keeps the
    /// label growing when a re-fetch fails instead of lying that it's fresh.
    pub(super) preview_updated_at: Option<Instant>,
    /// Active picker popup (directory, move-tab, resume, etc.) — `Some` iff
    /// `input_mode == InputMode::Picker`.
    pub(super) picker: Option<ActivePicker>,
    /// Draft agent/host choices over the directory or resume picker.
    pub(in crate::app) launch_options: Option<launch_options::LaunchOptions>,
    /// The active confirmation overlays, and preserves, the current input mode.
    pub(in crate::app) confirmation: Option<confirm::Confirmation<ConfirmAction>>,
    /// Download-consent questions from the hosts' connection tasks.
    ///
    /// The backends run on their own tasks and cannot open a popup; this is how
    /// they ask. Drained by the run loop only while nothing else owns the
    /// screen, so a question can never displace an open picker — an unread one
    /// simply waits in the channel.
    pub(super) consent_prompts: tokio::sync::mpsc::UnboundedReceiver<crate::backend::ConsentPrompt>,
    /// Hosts held down for the duration of a server upgrade: no backend, no
    /// connection task, no redial. Deliberately **not** the persisted `disabled`
    /// flag — a dashboard that dies mid-upgrade must not leave a host suspended
    /// in the user's config file.
    pub(super) upgrading: HashSet<HostId>,
    /// What each upgrading host owed its user: the sessions it killed, waiting
    /// for that host to come back so they can be resumed. Held until the
    /// reconnect edge fires, or until the upgrade reports a failure.
    pub(super) upgrade_restores: HashMap<HostId, Vec<RestoreSpec>>,
    /// Active directory-mark popup. `Some` iff `input_mode == InputMode::DirEdit`.
    pub(super) dir_edit: Option<DirEditState>,
    /// Active hosts popup. `Some` iff `input_mode == InputMode::HostEdit`.
    pub(super) host_edit: Option<HostEditState>,
    /// Active preferences overlay. `Some` iff `input_mode == InputMode::Prefs`.
    pub(super) prefs: Option<prefs::PrefsState>,
    /// Overlay fields persisted under `dashboard-overrides.json` `prefs`.
    pub(super) extra_prefs: prefs::PrefsOverrides,
    /// Ordered agent list (enabled flag). First enabled is the launch default.
    pub(super) agent_order: Vec<(AgentKind, bool)>,
    /// Persisted (icon, color) overrides keyed by canonicalized cwd. Loaded
    /// once at startup and saved on every popup confirmation.
    pub(super) directory_marks: HashMap<String, DirectoryMark>,
    /// Recent cwds used for launching sessions, most-recent first. Populated
    /// from disk on startup and pushed-to whenever the user launches a new
    /// session or resumes one. Shown as suggestions in the workdir picker.
    pub(super) recent_cwds: Vec<String>,
    /// Cached filesystem completions for the workdir picker so repeated Tab
    /// presses cycle through the same list rather than re-reading directories
    /// (which would fail once the text is completed past the original prefix).
    pub(super) workdir_completion: Option<WorkdirCompletion>,
    /// A window a just-spawned session should get selection on once it appears,
    /// with the instant it was set. `reload_sessions` selects the matching row
    /// then clears it — but if the launcher dies before writing a state file the
    /// id would linger, so the instant lets an unclaimed target age out (see
    /// [`PENDING_FOCUS_MAX_AGE`]).
    pub(super) pending_focus_window: Option<(WindowId, Instant)>,
    /// The pool session an attach is running for *right now* — drives the
    /// "Attaching…" overlay.
    ///
    /// An attach runs inline in the run loop: it plans the argv, spawns a window
    /// and (for a remote host) waits on the terminal backend, so the frame is
    /// frozen for the whole call. Set from the action *before* the pre-action
    /// draw and cleared when the attach returns, so `Enter` on a detached row
    /// acknowledges the keypress immediately instead of reading as a dead key
    /// for the round trip (§9).
    pub(super) attaching: Option<String>,
    /// Local windows whose launch just failed (`FailedToStart`), queued by
    /// `reload_sessions` for the run loop to bring to the foreground. The
    /// launcher can't focus its own window (it may be headless/remote — window
    /// control lives here, in the presentation layer), so it records the failed
    /// row and the dashboard focuses the held error window once, on the
    /// transition into `FailedToStart`.
    pub(super) failed_launch_focus_queue: Vec<WindowId>,
    /// Local windows to close because their session row departed without a clean
    /// kill (its state file vanished: crash, SIGKILL, or the file removed). Filled
    /// by `reload_sessions` (row removal) and the startup binding seed (dead-local
    /// -pid bindings), drained by the run loop, which calls `close_window`
    /// best-effort. Only populated on a `floating_sessions` backend (zellij), where
    /// an exited session's pane is an invisible leak buried in the shared
    /// sessions tab; elsewhere a window on screen is one whose occupant chose to
    /// stay, so nothing is queued.
    pub(super) reap_window_queue: Vec<WindowId>,
    /// What closing a session's window does to the session — `[remote]
    /// on_window_close`, resolved once at construction. Held rather than read
    /// from `config::get()` at the report, so the behaviour is a property of
    /// this dashboard rather than of whatever config file the test runner's
    /// machine happens to have.
    pub(super) on_window_close: config::OnWindowClose,
    /// Sessions to end on their host because the user closed the window showing
    /// them and [`Self::on_window_close`] says `close` (the default), each held
    /// until its [`CLOSE_ON_WINDOW_CLOSE_DELAY`] is up. Filled by
    /// `apply_detach_reports`, drained by the run loop via
    /// [`Self::take_due_session_closes`], which does the RPC.
    ///
    /// Queued rather than done inline for the reason every host call is: a
    /// remote kill is a blocking round trip, and `apply_detach_reports` runs on
    /// the UI thread outside `block_in_place`. The *delay* on top is what makes
    /// a terminal quitting non-destructive — see the constant.
    ///
    /// Each entry's row is already presumed dead, so the queue is a list of
    /// signals still owed, not of rows still shown.
    pub(super) pending_session_close: Vec<PendingClose>,
    /// A new legacy pool reservation whose window closed before the host
    /// published its launcher key. Only its original daemon may confirm it.
    unconfirmed_window_closes: Vec<UnconfirmedWindowClose>,
    /// Cached window→tab map for resolving local sessions' (display-only)
    /// `tab_id`. The launcher no longer snapshots the terminal for this (window
    /// control is presentation-layer; it may be headless/remote), so the
    /// dashboard fills it from its own snapshot — refreshed lazily, only when a
    /// local window isn't yet resolved (e.g. a freshly launched session), so the
    /// steady state costs no `kitten @ ls`.
    pub(super) window_tab_cache: HashMap<WindowId, TabId>,
    /// `(host, cwd) → tab` (with the window `w` created inside it) for every
    /// work tab the dashboard opened via `w`. Persisted to `work-tabs.json` and
    /// re-seeded on startup so `w` returns to the tab an earlier dashboard
    /// opened (the terminal keeps it alive across a restart) instead of spawning
    /// a duplicate. `w` validates the recorded tab against a live snapshot
    /// before switching and prunes entries whose tab is gone, so a stale map
    /// self-heals. Deliberately *not* a cwd scan — `w` only ever returns to tabs
    /// captain-miao created, never to an unrelated shell that happens to sit in
    /// the directory.
    pub(super) work_tabs: HashMap<(HostId, String), WorkTab>,
    /// Session-name index **per host**, never merged (§3): the shards are keyed
    /// by bare pid, so unioning them let a remote pid collide with a local one
    /// and hand a local row the remote's session id — which then flowed into
    /// restart, fork, and crash recovery. Look one up with [`App::index_for`],
    /// always keyed by the row's own host.
    pub(super) session_indexes: HashMap<HostId, SessionIndex>,
    /// Per-host session backends, aggregated into one view. `backends[0]` is
    /// this machine — the in-process [`Backend::Local`], or, under
    /// pooled-localhost, a `Remote` over a socket to the local daemon (never
    /// both: they read the same `sessions/` dir and `collect_sessions` doesn't
    /// dedup). The rest are remote (SSH) hosts. Reload unions their sessions,
    /// tagging each with its host.
    pub(super) backends: Vec<Backend>,
    /// What each *remote* backend was dialled from, parallel to `backends[1..]`
    /// (this machine has no configured identity and never takes part). This is
    /// the memory [`App::reconcile_backends_from`] needs to answer the only
    /// question a host edit asks — which connections are still the ones the
    /// config describes — so the rest can be carried across untouched.
    pub(in crate::app) backend_identities: Vec<ConnIdentity>,
    /// One change-signal handle per entry of `backends`, in the same order.
    /// Re-collected whenever `backends` changes — every backend, local included,
    /// now reports its own changes (§5), so the run loop has no filesystem
    /// knowledge of its own.
    pub(super) backend_events: Vec<BackendEvents>,
    /// The clipboard bridge's server child — see [`ClipboardSupervisor`].
    pub(super) clipboard_server: ClipboardSupervisor,
    /// Last-seen reconnect counter per remote host. A bump means the host went
    /// Disconnected → Connected, which fires the auto-reattach sweep (§7).
    pub(super) reconnect_epochs: HashMap<HostId, u64>,
    /// `(host, pool_session)` pairs whose attach window the run loop should
    /// respawn — filled by the reconnect sweep, drained like
    /// `failed_launch_focus_queue` (the reload has no terminal access).
    pub(super) pending_reattach: Vec<(HostId, String)>,
    /// `(host, token) → local window` for every session the dashboard has a
    /// window for — remote attaches (token = `pool_session`) and local spawns
    /// (token = `launch_id`). Populated when a session is opened, pruned when its
    /// window dies. See [`bindings`] and §6.
    pub(super) window_bindings: bindings::WindowBindings,
    /// The terminal instance this dashboard *drives* (`zellij:<session>` /
    /// `kitty:<socket|pid>`, from the active backend's
    /// [`Terminal::identity`](crate::terminal::Terminal::identity)), computed
    /// once at startup. Deliberately the backend's identity, not the
    /// ambient-env one: when zellij runs nested in Kitty the dashboard inherits
    /// `KITTY_WINDOW_ID` but every window it spawns or drives lives in zellij.
    /// Kitty window ids and zellij pane ids overlap, so this namespaces every
    /// window binding: a local session or a persisted binding stamped with a
    /// *different* terminal is foreign — its window is inert to this backend
    /// ([`App::foreign_terminal`], [`App::window_id_for_session`]). `None` when
    /// the dashboard runs outside a managed terminal.
    pub(super) terminal_identity: Option<String>,
    /// This dashboard's own `TERM`, read once at startup. The yardstick the
    /// detail panel measures a row's [`LauncherState::terminfo`] against: same value
    /// means the session renders against the same terminfo we do and there is
    /// nothing to say, so the panel dims it.
    pub(super) terminfo: Option<String>,
    /// Persisted window bindings from `window-bindings.json` whose `terminal`
    /// differs from [`App::terminal_identity`] — bindings another terminal's
    /// dashboard owns. Held out of `window_bindings` (never resolved, validated,
    /// or reaped here) and re-emitted verbatim by
    /// [`App::write_window_bindings_file`] so switching back to that terminal
    /// still finds each session's window. Seeded once at startup; static after.
    pub(super) foreign_bindings: Vec<state::WindowBinding>,
    /// Per-host emoji for the icon column, from the hosts config. A host with
    /// none configured falls back to a deterministic emoji derived from its
    /// label, so the column always reads as icons rather than truncated names.
    pub(super) host_icons: HashMap<HostId, String>,
    /// Commands for new SSH work tabs. Kept outside connection identity so an
    /// edit applies without replacing the host's live backend.
    pub(super) host_shell_commands: HashMap<HostId, String>,
    /// Per-host recent-dir cache for the workdir picker, seeded at connect and
    /// invalidated when a launch records a new cwd. The picker is cache-first
    /// (§9): switching hosts must render instantly, and the rule the whole
    /// picker follows is *never put a round trip between a keystroke and its
    /// echo*.
    workdir_generation: u64,
    recent_dirs_generation: HashMap<HostId, u64>,
    pub(super) recent_dirs_cache: HashMap<HostId, Vec<String>>,
    /// Last usable inventory for each host; refreshed only by explicit opens.
    pub(super) resume_cache: HashMap<HostId, Vec<ResumeCandidate>>,
    pub(super) last_table_rect: Option<Rect>,
    pub(super) last_preview_rect: Option<Rect>,
    pub(super) last_detail_rect: Option<Rect>,
    /// The header paw and its cats — see [`logo::LogoState`].
    pub(super) logo: logo::LogoState,
    pub(super) agent_logos: agent_logos::AgentLogos,
    pub(super) detail_width: u16,
    pub(super) preview_height: u16,
    /// Whether the last frame used the narrow vertical-stack layout (body width
    /// below `panels.narrow_max_width`). Set each draw; read by the mouse
    /// handler so the split-resize drags (a wide-only affordance) stay inert in
    /// the stacked layout.
    pub(super) narrow_layout: bool,
    /// User toggle for the preview panel. Manual toggle always wins — the
    /// panel renders iff this flag is true.
    pub(super) preview_visible: bool,
    /// Full session record, opened with `Space t s`. The side panel stays the glance.
    pub(super) session_detail: bool,
    pub(super) session_detail_scroll: usize,
    /// Last status per `(host, cwd)`. The UI thread only reads this; probes
    /// land through the event loop.
    pub(super) vcs: HashMap<(HostId, String), VcsSlot>,
    /// One command per checkout; unrelated checkouts can run concurrently.
    pub(super) vcs_commands: HashMap<(HostId, String), notifications::NotificationId>,
    pub(super) vcs_pushes: std::collections::VecDeque<vcs_confirm::PushConfirmation>,
    /// User toggle for the detail panel. Manual toggle always wins.
    pub(super) detail_visible: bool,
    /// First-draw defaults have been picked based on the initial viewport
    /// size. After this is set, viewport changes don't flip the visibility
    /// flags — user toggles are the only source of truth.
    pub(super) panels_initialized: bool,
    pub(super) drag: Option<DragTarget>,
    /// Timestamp + row target of the last left-click in the table. A
    /// second click on the same row within `DOUBLE_CLICK_THRESHOLD` is treated
    /// as a double-click and focuses that session's window.
    pub(in crate::app) last_click: Option<(Instant, launch::TableRow)>,
    /// Presentation copy of host-owned pins and follow-up flags. The backend
    /// owns automatic transitions and persistence; pin ordering stays local.
    pub(super) flags: HashMap<FlagKey, SessionFlags>,
    /// Monotonic counter for `SessionFlags::pin_seq`. Bumped each time a
    /// session is newly pinned so the most recent pin sorts to the top.
    pub(super) next_pin_seq: u64,
    /// Stable random names assigned per launcher_pid on first appearance.
    pub(super) random_names: HashMap<FlagKey, String>,
    /// Status flags awaiting re-application after a restart, keyed by the new
    /// window id (known the moment the replacement launches). When a session
    /// with that window id reappears under a fresh launcher pid,
    /// `reload_sessions` copies these flags onto it and drops the entry.
    pub(super) pending_flag_restores: HashMap<WindowId, SessionFlags>,
    /// Bumped on every mutation that could change `visible_sessions`'s result
    /// (session list, flags, search filter). Used as a cache key for the
    /// field below.
    mutation_version: u64,
    /// Indices into `self.sessions` in display order, cached until
    /// `mutation_version` advances. Avoids re-filtering and re-sorting on
    /// the many per-frame `visible_sessions` calls.
    cached_visible: RefCell<Option<(u64, Vec<usize>)>>,
    /// Last successfully written session snapshot. `save_session_snapshot`
    /// short-circuits when the next payload would be identical, avoiding a
    /// per-fs-event atomic write+rename on no-op reloads.
    last_snapshot: RefCell<Option<Vec<SessionSnapshotEntry>>>,
    /// Last-written `window-bindings.json` payload. `write_window_bindings_file`
    /// short-circuits when unchanged (same rationale as `last_snapshot`):
    /// bindings only move on spawn/attach/detach/prune, rare relative to the
    /// per-fs-event reloads that call it.
    last_bindings: RefCell<Option<Vec<state::WindowBinding>>>,
    /// User toggle for OS-sleep prevention. When true *and* at least one
    /// session is `Active`/`Compacting`, `sleep_inhibitor` runs `caffeinate`
    /// to keep the system awake. Defaults to true; persisted in overrides.
    pub(super) prevent_sleep_enabled: bool,
    /// Process handle for the running `caffeinate` subprocess. Driven by
    /// `update_sleep_inhibitor`, which is called after every reload and
    /// whenever the toggle flips.
    pub(super) sleep_inhibitor: crate::sleep::SleepInhibitor,
    /// Directory-existence predicate used to validate workdir-picker
    /// submissions. A seam so tests can stub which paths "exist" without
    /// touching the real filesystem; production uses `path_is_dir`.
    pub(super) dir_exists: fn(&str) -> bool,
}

/// Default `App::dir_exists`: does `path` name an existing directory?
fn path_is_dir(path: &str) -> bool {
    std::path::Path::new(path).is_dir()
}

/// The last path component of `cwd` (its basename), falling back to the whole
/// string when there is none. Shared by the work-tab title and the
/// session-tab-title template.
pub(super) fn cwd_basename(cwd: &str) -> &str {
    std::path::Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cwd)
}

/// A typed workdir query that already looks like a path rather than a filter
/// fragment. Remote ranking uses this instead of a per-keystroke stat.
fn typed_looks_like_path(typed: &str) -> bool {
    typed.starts_with('~') || typed.starts_with('.') || typed.contains('/')
}

/// Host-canonical spelling of a workdir-picker query. A bare name becomes
/// `~/name` so it never resolves through the process cwd (Linux `/sys` when a
/// daemon's cwd is `/`).
fn canonicalize_typed_workdir(typed: &str) -> String {
    let typed = typed.trim();
    if typed.is_empty() {
        return String::new();
    }
    if typed_looks_like_path(typed) {
        return typed.to_string();
    }
    format!("~/{typed}")
}

/// How well `path` matches a workdir-picker query. Higher is better: exact
/// path, exact basename, path-prefix, basename-prefix, then substring.
fn workdir_match_quality(query: &str, path: &str) -> i32 {
    if query.is_empty() {
        return 0;
    }
    let q = query.trim().trim_end_matches('/').to_lowercase();
    let p = path.trim_end_matches('/').to_lowercase();
    if p == q {
        return 400;
    }
    let base = p.rsplit('/').next().unwrap_or(&p);
    if base == q {
        return 300;
    }
    if p.starts_with(&q) && p[q.len()..].starts_with('/') {
        return 250;
    }
    if base.starts_with(&q) {
        return 200;
    }
    if p.contains(&q) {
        return 100;
    }
    0
}

/// Path segment the agent puts its worktrees under, relative to the repo root.
const WORKTREE_SEGMENT: &str = "/.claude/worktrees/";

/// Split a cwd into `(repo root, worktree name)` when it sits inside the
/// agent's default worktree layout, else `(cwd, None)`.
///
/// Pure string work on purpose — no `git rev-parse`, no filesystem. The
/// dashboard is a viewer that must answer this for **remote** rows too, whose
/// filesystem it cannot touch, and it answers it on render paths where a
/// subprocess per row is out of the question. The cost is that a worktree
/// relocated by a `WorktreeCreate` hook, or one made by hand with
/// `git worktree add ../elsewhere`, isn't recognized — it just reads as an
/// ordinary directory, which is the same behaviour as before this existed.
///
/// The name may itself contain `/` (the agent allows `feature/auth`), so the
/// whole remainder is the name rather than its first segment.
pub(super) fn split_worktree(cwd: &str) -> (&str, Option<&str>) {
    let trimmed = cwd.trim_end_matches('/');
    // Filesystem root: trimming ate the whole string, and `""` is not a path.
    if trimmed.is_empty() {
        return (cwd, None);
    }
    match trimmed.find(WORKTREE_SEGMENT) {
        Some(i) => {
            let name = &trimmed[i + WORKTREE_SEGMENT.len()..];
            let root = &trimmed[..i];
            // A trailing `/.claude/worktrees` with nothing after it is the
            // container, not a worktree.
            if name.is_empty() {
                (trimmed, None)
            } else {
                (root, Some(name))
            }
        }
        None => (trimmed, None),
    }
}

/// The key a cwd's directory mark (icon + colour) is stored and looked up
/// under: the **repo root**, so every worktree of a project inherits the mark
/// the project was given and `Space i` on a worktree row edits that one mark
/// rather than minting a per-worktree copy nothing else reads. A mark answers
/// "which project is this row", and a worktree does not change the answer.
pub(super) fn dir_mark_key(cwd: &str) -> &str {
    split_worktree(cwd).0
}

/// Basename for display, naming both halves inside a worktree
/// (`captain-miao@feature-auth`) and the plain basename elsewhere. Used for tab
/// titles, where the worktree name alone would be an orphan — several repos can
/// hold a `feature-auth`, and the tab bar is the one place with no other clue
/// which checkout a tab belongs to.
pub(super) fn display_basename(cwd: &str) -> std::borrow::Cow<'_, str> {
    match split_worktree(cwd) {
        (root, Some(name)) => format!("{}@{}", cwd_basename(root), name).into(),
        (path, None) => cwd_basename(path).into(),
    }
}

/// The emoji-picker rows, built once from the static `emojis` data and cached.
/// `open_emoji_picker` clones the returned list per open instead of rebuilding
/// ~2k rows from scratch each time (`Ctrl-E`).
fn emoji_picker_items() -> Vec<PickerItem> {
    static ITEMS: OnceLock<Vec<PickerItem>> = OnceLock::new();
    ITEMS
        .get_or_init(|| {
            emojis::iter()
                .map(|e| {
                    let name = e.name();
                    let filter = match e.shortcode() {
                        Some(sc) => format!("{name} {sc}"),
                        None => name.to_string(),
                    };
                    PickerItem::new(name)
                        .with_filter_text(filter)
                        .with_prefix(e.as_str(), ratatui::style::Color::Reset)
                        .with_payload(e.as_str())
                })
                .collect()
        })
        .clone()
}

/// Key for the per-session override maps: `(host, launcher_pid)`. Host-qualified
/// so a remote pid can't collide with a local one (or another host's).
pub(super) type FlagKey = (HostId, u32);

/// The flag-map key for a session.
pub(super) fn flag_key(s: &LauncherState) -> FlagKey {
    (s.host.clone(), s.launcher_pid)
}

/// How long an attach has to survive before a failure is read as "the link
/// died" rather than "it never got going". Sized for the slow half of a real
/// attach — an ssh handshake plus shpool's connect — not for a refusal, which
/// comes back at once.
///
/// Also handed to the attach wrapper (`backend::report_on_exit_argv`), which
/// applies the same test to decide whether to hold its window open, so the two
/// can't drift.
pub(crate) const ATTACH_STARTUP_GRACE: Duration = Duration::from_secs(10);

/// Whether a finished attach's window has anything left worth looking at, given
/// how long it ran and how it exited.
///
/// The wrapper applies this same test to decide whether to keep its window (see
/// [`ATTACH_STARTUP_GRACE`], which it is passed), so the two outcomes agree on
/// which windows are on screen; this side decides what the dashboard does about
/// them:
///
/// * **Spent** — it attached, ran, and ended (a clean detach, a broken pipe, a
///   dead ControlMaster). The wrapper exits, so the window is already closing;
///   the close here is the backstop for a wrapper that never ran (no resolvable
///   reporter exe) or a backend that held the window anyway.
/// * **Refused** — it exited non-zero almost immediately: the busy guard, a
///   stale name, an ssh that couldn't authenticate. The wrapper is holding the
///   window at its "press Enter" prompt, because it has the only copy of that
///   error (the dashboard never sees the attach's stderr), so the dashboard
///   leaves it alone and points at it instead.
///
/// 129/130/143 are 128 + HUP/INT/TERM — exactly the signals the wrapper traps,
/// and each one means the window was torn down under it (closing a window
/// SIGHUPs its foreground group). That is never a refusal, so it counts as spent
/// whatever the duration says; without the carve out, closing a window within
/// the grace would be announced as a failed attach, pointing at a window that no
/// longer exists. The range is spelled out rather than tested as `>= 128`
/// because **ssh exits 255**, which that would swallow — and 255 is precisely
/// the ambiguous status the duration is there to resolve.
///
/// Both halves of the remaining test are load-bearing. Status alone can't
/// separate the rest: ssh reports a mid-session drop and a failure to connect
/// with the same 255. Duration alone can't either: it would keep a window for
/// every session someone detaches inside the grace. A missing status (a reporter
/// that couldn't determine one) reads as clean — closing a window that had an
/// error in it is a milder failure than leaving a corpse on screen after every
/// dropped link.
/// How long a session waits between its window being closed and being ended
/// (`[remote] on_window_close = "close"`).
///
/// The delay is the guard, not a nicety. A report says "this window's pty went
/// away", and the case that must not be mistaken for a deliberate close is a
/// terminal *quitting*, which tears down every window at once — the dashboard's
/// own among them. `ReportOrigin::Backlog` covers the reports that arrive after
/// we're gone; this covers the sliver where we're still running. The dashboard
/// installs no SIGHUP handler and its `event::poll` fails on a dead pty, so it
/// dies within milliseconds of that teardown: outliving a whole second of it is
/// not something a quitting terminal does, while a session ending a second after
/// you close its window reads as immediate.
///
/// A queued close is therefore **dropped if the dashboard exits first**, quit
/// included. That is the right way round: the cost of dropping one is a session
/// left running, which `X` fixes in a keystroke; the cost of the reverse is a
/// terminal quit that ends every session on the host — the exact thing pooling
/// exists to prevent.
///
/// None of it is on screen. The row is presumed dead when the close is *queued*
/// (`apply_detach_reports`), not when it fires, so this second is a delay on the
/// signal alone — a guard the user waits out is indistinguishable from a slow
/// dashboard, and the row it leaves behind is a misleading one at that.
const CLOSE_ON_WINDOW_CLOSE_DELAY: Duration = Duration::from_secs(1);

/// One session waiting out [`CLOSE_ON_WINDOW_CLOSE_DELAY`] before it is ended.
pub(super) struct PendingClose {
    pub(super) host: HostId,
    pub(super) key: state::SessionKey,
    token: String,
    /// When the kill may go out. Compared against a caller-supplied `now`, so
    /// the wait is testable without one.
    pub(super) due: Instant,
}

struct UnconfirmedWindowClose {
    host: HostId,
    token: String,
    launch: launch::UnconfirmedLaunch,
    published: Option<crate::backend::PublishedOpen>,
    due: Instant,
}

/// Where a batch of detach reports came from, which decides whether ending the
/// session behind a closed window is on the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReportOrigin {
    /// Drained while the dashboard was running, so it watched the window die:
    /// a close is the user's doing and `[remote] on_window_close` applies.
    Live,
    /// Drained at startup — reports left by windows that died while the
    /// dashboard was down. **Never** ends a session, because the biggest batch
    /// of these is the one a quitting terminal produces: it SIGHUPs every attach
    /// window on its way out, and the dashboard (living in that same terminal)
    /// dies with them. By status alone that is indistinguishable from the user
    /// closing each window by hand, so quitting the terminal would end every
    /// session on the host.
    Backlog,
}

/// Whether an attach ended because the **window** was taken away from it, rather
/// than because the attach itself finished or failed.
///
/// This is the whole basis for `[remote] on_window_close`, so it is deliberately
/// narrow — 129 and nothing else:
///
/// * `129` (128 + SIGHUP) — the terminal tore the pty down under a live attach.
///   That is what closing a window (or its tab) does, and nothing else routinely
///   produces it.
/// * `255` — ssh, for a dropped link *and* a failure to connect alike. The
///   window goes away here too, but the session is precisely what survived the
///   failure; ending it would turn every flaky link, and every laptop resume,
///   into lost work.
/// * `0` — the attach returned: an in-session shpool detach, which already means
///   "leave it running".
/// * `130`/`143` — SIGINT/SIGTERM. Spent, so the window closes, but they reach
///   the wrapper by routes that aren't a window closing (a Ctrl-C in the pane, a
///   stray `kill`), and the default here ends a session. Not worth the guess.
fn closed_by_the_user(status: Option<i32>) -> bool {
    status == Some(129)
}

fn attach_window_is_spent(held_for: Duration, status: Option<i32>) -> bool {
    match status {
        None | Some(0) => true,
        // 128 + HUP / INT / TERM.
        Some(129 | 130 | 143) => true,
        Some(_) => held_for >= ATTACH_STARTUP_GRACE,
    }
}

/// Whether a session matches a `FlagKey`, without allocating the session's own
/// key (which clones the host `String`). For the per-row `position`/`find`
/// scans that only need equality, not a key.
pub(super) fn matches_key(s: &LauncherState, key: &FlagKey) -> bool {
    s.host == key.0 && s.launcher_pid == key.1
}

/// The dashboard's own tab label: the binary's name, carrying the attention
/// count when there is one.
///
/// `0` renders as a bare `miao` rather than `miao (0)`. The number exists to
/// catch the eye from a tab bar the dashboard isn't on; one that is *always*
/// there stops doing that, and a parenthesised zero reads like a defect besides.
/// Pure, so the one thing about this feature that is worth pinning is testable
/// without a terminal.
pub(super) fn dashboard_tab_title(attention: usize) -> String {
    if attention == 0 {
        "miao".to_string()
    } else {
        format!("miao ({attention})")
    }
}

/// Pluralize "session" for the restart-confirmation prompts and the hosts
/// panel's per-host count.
pub(super) fn plural_sessions(n: usize) -> &'static str {
    if n == 1 { "session" } else { "sessions" }
}

/// Start this host's daemon if it isn't already up, for pooled-localhost
/// (§10.1). `daemon ensure` is idempotent and self-daemonizing, so this is safe
/// to run on every dashboard start; it prints the socket path, which we ignore
/// (the path is a shared constant — `state::server_sock_path`).
///
/// Errors when the server binary isn't installed, which is the case worth
/// reporting: pooled mode is opt-in, so a user who set the flag and has no
/// `miao-server` wants to know rather than silently get direct-local.
fn ensure_local_daemon() -> anyhow::Result<()> {
    use std::process::{Command, Stdio};
    let out = Command::new("miao-server")
        .args(["daemon", "ensure"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| anyhow::anyhow!("cannot run `miao-server daemon ensure`: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "`miao-server daemon ensure` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// The `HostId` this machine's pooled backend is tagged with. Not `"local"` —
/// that label is reserved for the in-process backend and gates behaviour
/// (`is_local()`) that a pooled session genuinely doesn't want.
fn local_host_label() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "this-host".to_string())
}

/// Title for the resume picker, naming the host it is listing — the scope is
/// part of the question, since `Ctrl-h` switches it (§9).
fn resume_picker_title(host: &HostId) -> String {
    if host.is_local() {
        "Resume Session".to_string()
    } else {
        format!("Resume Session on {}", host.0)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
/// The user-set flags for one session, as the dashboard holds them. The
/// host-owned sidecar of the same name is what a pooled host persists.
pub(super) struct SessionFlags {
    #[serde(default)]
    pub pinned: bool,
    /// Monotonic sequence number assigned when `pinned` was last set true.
    /// Higher = more recently pinned. Used to order pinned sessions so the
    /// last one pinned floats to the very top. Unused when `pinned == false`.
    /// Only meaningful within one dashboard run; on restart restore it is
    /// used solely for relative ordering and then re-issued a fresh value.
    #[serde(default)]
    pub pin_seq: u64,
    #[serde(default)]
    pub follow_up: bool,
}

impl SessionFlags {
    pub fn is_default(&self) -> bool {
        !self.pinned && !self.follow_up
    }
}

/// Shared ordering for real sessions and pending launches. A pending launch
/// is attached-in-progress, unflagged, and has a creation time but no pid.
fn session_sort_key(
    status: &SessionStatus,
    flags: SessionFlags,
    detached: bool,
    updated_at: u64,
    active_since: Option<u64>,
) -> (u8, i64) {
    let active = status.is_busy();
    let attention = status.needs_attention();
    // A pooled session with no window on this screen sinks to the very
    // bottom — it's running somewhere else, so it shouldn't compete for
    // the eye with what's in front of you (§9).
    //
    // Detachment is the **first** key after an explicit pin: no status
    // lifts a row out of the tier, not even a live approval or decision
    // prompt. Those are urgent, but they are urgent *elsewhere* — the
    // prompt can't be answered until you attach, so seating it above
    // the sessions actually on this screen buries the work you can do
    // now. `follow_up` is the same argument twice over, since it is
    // auto-armed on every Active→Idle, so a detached session that
    // merely finished a turn would otherwise homestead the attention
    // block. The one thing that still wins is `pinned`: that's a
    // deliberate per-row "keep this in front of me", and honouring it
    // is the whole point of the key.
    // Ranks 1–2 cover what `is_attention_row` unions (a needs-attention
    // or at-rest follow-up row); kept split here because ordering needs
    // the finer tiers, and with the detached tier taking precedence over
    // both an attention row that is also detached lands in 6.
    // `jump_to_next_attention` skips that same row for the same reason
    // it sinks here — the prompt can't be answered until you attach —
    // so the sort and the jump target stay in agreement. Changing the
    // predicate on either side means revisiting the other.
    let rank: u8 = if flags.pinned {
        0
    } else if detached {
        6
    } else if attention {
        1
    } else if flags.follow_up && !active {
        2
    } else if !active {
        4
    } else {
        5
    };
    // Pinned: most-recently-pinned first (negate seq so larger sorts before smaller).
    // Attention groups (approval + follow_up): oldest
    // first so the longest-waiting session surfaces at the top of its
    // tier. Active group: sort by when the session entered the active
    // state so the order stays stable during a turn (updated_at churns
    // on every tool event). Everything else: newest updated_at first.
    let time_key: i64 = if rank == 0 {
        -(flags.pin_seq as i64)
    } else if rank == 1 || rank == 2 {
        updated_at as i64
    } else if active {
        -(active_since.unwrap_or(updated_at) as i64)
    } else {
        -(updated_at as i64)
    };
    (rank, time_key)
}

impl App {
    // =============================================================================
    // Construction
    // =============================================================================

    pub(super) fn new() -> Self {
        let home_dir = crate::roots::home()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_default();
        // Give the backends somewhere to ask about downloads before any of them
        // is constructed below — a connection task can start probing
        // immediately, and with no channel set it would (safely) refuse.
        let (consent_tx, consent_rx) = tokio::sync::mpsc::unbounded_channel();
        crate::backend::set_consent_channel(consent_tx);
        let cfg = crate::config::get();
        let (keymap, keybind_warnings) = keymap::Keymap::from_config(&cfg.keybinds);
        // Surface config problems the TUI would otherwise hide (it swallows
        // stderr, so notifications must surface them): a
        // whole-file parse failure that reverted everything to defaults, then any
        // malformed `[keybinds]` entries.
        let mut warnings: Vec<String> = cfg.load_warning.iter().cloned().collect();
        warnings.extend(keybind_warnings);
        let status_msg = (!warnings.is_empty()).then(|| warnings.join("; "));
        let status_is_error = status_msg.is_some();
        // Seed the log with them too. Startup warnings are the messages most
        // likely to be overwritten before they're read — they land before the
        // user has looked at the screen at all.
        let mut messages = messages::MessageLog::default();
        let mut notifications = notifications::Notifications::default();
        if let Some(msg) = &status_msg {
            messages.push(msg, notifications::Level::Warning);
            notifications.push(notifications::Level::Warning, msg.clone(), Instant::now());
        }

        // Only this machine is built here; every configured host is dialled by
        // the reconcile below, which is the same path a hosts-panel edit takes —
        // startup is just the case where nothing is live yet. It also subscribes
        // (every backend reports its own changes now, §5, so the run loop needs
        // no filesystem watcher of its own).
        let backends = vec![Self::this_machine_backend()];

        let mut app = Self {
            sessions: Vec::new(),
            launches: Default::default(),
            table_rows: Vec::new(),
            table_state: TableState::default(),
            should_quit: false,
            home_dir,
            status_msg,
            status_is_error,
            notifications,
            messages,
            message_view: None,
            upgrade_notices: None,
            dashboard_state: dashboard_state::DashboardState::default(),
            input_mode: InputMode::Normal,
            search_input: self::picker::TextInput::new(),
            search_filter: None,
            pending_g: false,
            pending_prefix: Vec::new(),
            keymap,
            help_scroll: 0,
            help_rows: 0,
            capabilities: crate::terminal::get().capabilities(),
            new_session_agent: AgentKind::from_cli(&cfg.launcher.default_agent).unwrap_or_default(),
            sessions_layout: cfg.terminal.sessions_layout.unwrap_or_default(),
            preview_text: None,
            preview_lines: None,
            preview_max_width: 0,
            preview_window_id: None,
            preview_dirty_since: None,
            preview_scroll: 0,
            preview_h_scroll: 0,
            focused: true,
            preview_fetched_at: None,
            preview_updated_at: None,
            picker: None,
            launch_options: None,
            confirmation: None,
            consent_prompts: consent_rx,
            upgrading: HashSet::new(),
            upgrade_restores: HashMap::new(),
            dir_edit: None,
            host_edit: None,
            prefs: None,
            extra_prefs: prefs::PrefsOverrides::default(),
            agent_order: prefs::default_agent_list(),
            directory_marks: HashMap::new(),
            recent_cwds: Vec::new(),
            workdir_completion: None,
            pending_focus_window: None,
            attaching: None,
            failed_launch_focus_queue: Vec::new(),
            reap_window_queue: Vec::new(),
            on_window_close: cfg.remote.on_window_close,
            pending_session_close: Vec::new(),
            unconfirmed_window_closes: Vec::new(),
            window_tab_cache: HashMap::new(),
            work_tabs: HashMap::new(),
            session_indexes: HashMap::new(),
            backends,
            backend_identities: Vec::new(),
            backend_events: Vec::new(),
            clipboard_server: ClipboardSupervisor::default(),
            reconnect_epochs: HashMap::new(),
            pending_reattach: Vec::new(),
            window_bindings: bindings::WindowBindings::default(),
            terminal_identity: crate::terminal::get().identity(),
            terminfo: std::env::var("TERM")
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            foreign_bindings: Vec::new(),
            host_icons: HashMap::new(),
            host_shell_commands: HashMap::new(),
            operations: Default::default(),
            persistence: None,
            launch_notices: HashMap::new(),
            pending_flags: HashMap::new(),
            pending_actions: Default::default(),
            restart_ready: Default::default(),
            recent_dirs_cache: HashMap::new(),
            workdir_generation: 0,
            recent_dirs_generation: HashMap::new(),
            resume_cache: HashMap::new(),
            last_table_rect: None,
            last_preview_rect: None,
            last_detail_rect: None,
            logo: logo::LogoState::new(),
            agent_logos: agent_logos::AgentLogos::default(),
            detail_width: crate::config::get().ui.panels.detail_default_width,
            preview_height: 0,
            narrow_layout: false,
            preview_visible: true,
            session_detail: false,
            session_detail_scroll: 0,
            vcs: HashMap::new(),
            vcs_commands: HashMap::new(),
            vcs_pushes: std::collections::VecDeque::new(),
            detail_visible: true,
            panels_initialized: false,
            drag: None,
            last_click: None,
            flags: HashMap::new(),
            next_pin_seq: 0,
            random_names: HashMap::new(),
            pending_flag_restores: HashMap::new(),
            mutation_version: 0,
            cached_visible: RefCell::new(None),
            last_snapshot: RefCell::new(None),
            last_bindings: RefCell::new(None),
            // Default ON when an inhibitor backend is present, OFF otherwise.
            // This keeps the feature out of the way on systems where the
            // user couldn't act on it (no caffeinate, no systemd-inhibit).
            prevent_sleep_enabled: crate::sleep::supported(),
            sleep_inhibitor: crate::sleep::SleepInhibitor::new(),
            dir_exists: path_is_dir,
        };
        app.reconcile_backends();
        app
    }

    // =============================================================================
    // Sort invalidation, and the cursor anchor
    // =============================================================================

    /// Invalidate the derived caches (visible order, dir labels) after a
    /// mutation, and apply `cursor` to the table selection.
    ///
    /// The cursor argument is **required, with no default**, because the
    /// selection is a bare index into the *sorted* projection: any mutation
    /// that touches a sort key slides rows past it, so the index survives while
    /// the session it names does not. Bumping the version invalidates the order
    /// cache and says nothing about the index derived from it — which is
    /// precisely how four binding paths ended up re-iconing a row and leaving
    /// the cursor on whichever session took its slot. Every answer in [`Cursor`]
    /// is deliberately in use here, so there is no safe default to pick
    /// silently; making the caller name one is the whole point.
    ///
    /// **Call this only once the mutation has fully landed.** Unlike the bare
    /// version bump it replaced, every arm below *reads* the visible order —
    /// `clamp_selection`/`reset_selection`/`reselect` all resolve it, which
    /// recomputes the index list and re-caches it under the freshly bumped
    /// version. Invalidating mid-mutation therefore doesn't invalidate anything:
    /// it re-caches the *stale* projection as current, and since `cached_visible`
    /// holds indices into `sessions`, a later shrink of that Vec then indexes out
    /// of bounds. `reload_sessions` did exactly that and panicked on every reload
    /// that dropped a row.
    pub(super) fn mark_dirty(&mut self, cursor: Cursor) {
        // Read the anchor *before* the bump, while the cached order still
        // describes the pre-mutation list.
        let anchor = matches!(cursor, Cursor::FollowSession)
            .then(|| self.anchored_key())
            .flatten();
        self.mutation_version = self.mutation_version.wrapping_add(1);
        match cursor {
            // No anchor (cold cache — see `anchored_key`) degrades to holding
            // the index, which is what this did before the cursor existed.
            Cursor::FollowSession => match anchor {
                Some(key) => self.reselect(&key),
                None => self.clamp_selection(),
            },
            Cursor::Follow(key) => self.reselect(&key),
            Cursor::HoldIndex => self.clamp_selection(),
            Cursor::Top => self.reset_selection(),
        }
    }

    /// The selected session's key as of the **last computed** visible order, or
    /// `None` when that cache is cold.
    ///
    /// Deliberately does not recompute on a miss, unlike every other reader.
    /// [`mark_dirty`](Self::mark_dirty) calls this after the mutation has
    /// already landed, so a recompute would sort the *new* list and hand back
    /// the session that just took the cursor's slot — the exact wrong answer,
    /// and one indistinguishable from the right one. `None` instead lets the
    /// caller fall back to holding the index. In the running dashboard the
    /// cache is warm whenever this runs (every frame draws the list, and
    /// mutations land between frames); a cold read is a test that mutated
    /// before anything rendered.
    fn anchored_key(&self) -> Option<FlagKey> {
        let i = self.table_state.selected()?;
        let cache = self.cached_visible.borrow();
        let (version, indices) = cache.as_ref()?;
        if *version != self.mutation_version {
            return None;
        }
        self.sessions.get(*indices.get(i)?).map(flag_key)
    }

    // =============================================================================
    // Per-session flags, and the bell
    // =============================================================================

    pub(super) fn flags_of(&self, key: &FlagKey) -> SessionFlags {
        self.flags.get(key).copied().unwrap_or_default()
    }

    pub(super) fn is_follow_up(&self, key: &FlagKey) -> bool {
        self.flags_of(key).follow_up
    }

    /// How many sessions are soliciting attention right now — the number the
    /// dashboard's own tab label carries (see [`dashboard_tab_title`]).
    ///
    /// Counted over *every* session, not the visible projection: a search filter
    /// narrows what you are looking at, never what wants you, and the tab label is
    /// read precisely when the dashboard is not on screen.
    pub(super) fn attention_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| self.is_attention_row(s))
            .count()
    }

    /// Whether a session is currently soliciting attention: one that either
    /// needs a live response (approval / decision / failed-to-start, plus
    /// review-pending via `needs_attention`) or carries a user follow-up flag
    /// while at rest. This is the union of the attention sort-ranks in
    /// `compute_visible_indices` (which splits it into finer tiers for
    /// ordering); `jump_to_next_attention` uses it minus the detached rows,
    /// which it can't act on from here.
    pub(super) fn is_attention_row(&self, s: &LauncherState) -> bool {
        let flags = self.flags_of(&flag_key(s));
        s.status.needs_attention() || (flags.follow_up && !s.status.is_busy())
    }

    /// Apply bell sentinels dropped into the sessions dir by
    /// `miao focus --window-id <id>`. Each pid that still has a live
    /// session gets `follow_up = true`; entries for dead pids are silently
    /// dropped. Persists only the flags that actually changed.
    pub(super) fn apply_bell_signals(&mut self, pids: Vec<u32>) {
        // Bell sentinels come from `miao focus --window-id`, which only
        // ever targets local windows, so these pids are local.
        let alive: HashSet<u32> = self
            .sessions
            .iter()
            .filter(|s| s.host.is_local())
            .map(|s| s.launcher_pid)
            .collect();
        let mut armed = Vec::new();
        for pid in pids {
            let key = (HostId::local(), pid);
            if !alive.contains(&pid) || self.flags_of(&key).follow_up {
                continue;
            }
            self.update_flags(key.clone(), Cursor::FollowSession, |f| {
                f.follow_up = true;
            });
            armed.push(key);
        }
        self.persist_flags(armed);
    }

    /// Adopt the flags a host serves for its own sessions (§9).
    ///
    /// Pins and bells live in each host's shared sidecar, not in this
    /// dashboard's `dashboard-overrides.json`, so every dashboard attached to
    /// the host — and a phone-ssh user on the box itself — sees the same ones,
    /// and they survive a dashboard restart. `App.flags` stays the single
    /// in-memory source the sort and filter read; this just keeps it in step
    /// with what the host says. `pin_seq` is deliberately *not* adopted: pin
    /// ordering is a local presentation concern, so a locally-issued sequence
    /// number is kept when the flag itself doesn't change.
    fn adopt_host_flags(&mut self) {
        let served: Vec<(FlagKey, HostSessionFlags)> = self
            .sessions
            .iter()
            .filter_map(|s| s.flags.map(|f| (flag_key(s), f)))
            .collect();
        for (key, host_flags) in served {
            if self.pending_flags.contains_key(&key) {
                continue;
            }
            let mine = self.flags_of(&key);
            if mine.pinned == host_flags.pinned && mine.follow_up == host_flags.follow_up {
                continue;
            }
            // Newly pinned by someone else: issue a local sequence number so it
            // sorts among this dashboard's pins like any other.
            let seq = if host_flags.pinned && !mine.pinned {
                self.next_pin_seq = self.next_pin_seq.wrapping_add(1);
                self.next_pin_seq
            } else {
                mine.pin_seq
            };
            self.update_flags(key, Cursor::FollowSession, move |f| {
                f.pinned = host_flags.pinned;
                f.follow_up = host_flags.follow_up;
                f.pin_seq = seq;
            });
        }
    }

    /// Persist explicit UI changes through the owning backend. Both local and
    /// remote backends use the shared host store; the dashboard keeps only a
    /// presentation copy of flags.
    fn persist_flags(&mut self, keys: impl IntoIterator<Item = FlagKey>) {
        for key in keys {
            let Some(backend) = self.backend_for(&key.0) else {
                continue;
            };
            let flags = self.flags_of(&key);
            let wanted = HostSessionFlags {
                pinned: flags.pinned,
                follow_up: flags.follow_up,
            };
            let session = SessionKey::from_launcher_pid(key.1);
            let operation = format!("flags:{}:{}", key.0.0, key.1);
            let remote = match backend {
                Backend::Local(host) => {
                    self.persist(operation, host.write_session_flags(session, wanted));
                    continue;
                }
                Backend::Remote(remote) => remote.clone(),
            };
            if !self.operations.has_capacity() && !self.operations.contains(&operation) {
                self.notify(
                    notifications::Level::Error,
                    "Session flags were not saved: too many operations are running".into(),
                );
                continue;
            }
            self.pending_flags.insert(key.clone(), wanted);
            self.start_operation(
                operation,
                format!("Saving session flags…\n{}", key.0.0), None,
                async move { Ok(remote.set_session_flags(session, wanted).await) },
                move |app, ok| {
                    let latest = app.pending_flags.remove(&key);
                    if !ok {
                        app.notify(notifications::Level::Error, format!("Could not confirm saved session flags on {}; check the host before retrying", key.0.0));
                    }
                    if latest.is_some_and(|latest| latest != wanted) {
                        app.persist_flags([key]);
                    }
                },
            );
        }
    }

    /// Mutate a session's flags; removes the entry entirely if the result is
    /// all-false to keep the map sparse.
    /// Every flag here (pinned / follow-up) is a sort key, so this takes a
    /// [`Cursor`] like any other re-sorting mutation rather than picking one
    /// for its callers — clearing a bell deliberately wants a different answer
    /// from setting one.
    pub(super) fn update_flags(
        &mut self,
        key: FlagKey,
        cursor: Cursor,
        update: impl FnOnce(&mut SessionFlags),
    ) {
        let mut f = self.flags_of(&key);
        update(&mut f);
        if f.is_default() {
            self.flags.remove(&key);
        } else {
            self.flags.insert(key, f);
        }
        self.mark_dirty(cursor);
    }

    /// Re-adopt status flags carried over from a restart. Each restart records
    /// the replacement window id in `pending_flag_restores`; when that window's
    /// fresh launcher shows up here, copy the saved flags onto its new pid and
    /// drop the pending entry. Match is by window id rather than pid (which
    /// changed across the restart) because kitty hands out a brand-new id for
    /// the relaunched window. Persists through the owning backend; returns
    /// whether any flags were applied.
    pub(super) fn apply_pending_flag_restores(&mut self) -> bool {
        if self.pending_flag_restores.is_empty() {
            return false;
        }
        let mut matched: Vec<(FlagKey, WindowId, SessionFlags)> = self
            .sessions
            .iter()
            .filter_map(|s| {
                let wid = self.window_id_for_session(s)?;
                self.pending_flag_restores
                    .get(&wid)
                    .map(|f| (flag_key(s), wid, *f))
            })
            .collect();
        if matched.is_empty() {
            return false;
        }
        // Apply oldest-pinned first so the re-issued pin sequence numbers
        // preserve the sessions' relative pin order.
        matched.sort_by_key(|(_, _, f)| f.pin_seq);
        let mut restored: Vec<FlagKey> = Vec::with_capacity(matched.len());
        for (key, wid, mut f) in matched {
            // The saved pin_seq lived in the previous run's sequence space; it
            // ordered the batch above but would clash with the live counter, so
            // re-issue a fresh one that sorts above existing pins.
            if f.pinned {
                self.next_pin_seq += 1;
                f.pin_seq = self.next_pin_seq;
            }
            self.flags.insert(key.clone(), f);
            self.pending_flag_restores.remove(&wid);
            restored.push(key);
        }
        // The replacement has fresh flags on its host. Persist what carried
        // over so the next reload adopts the restored values.
        let restored_local_pin = restored
            .iter()
            .any(|key| key.0.is_local() && self.flags_of(key).pinned);
        self.persist_flags(restored);
        if restored_local_pin {
            self.save_overrides();
        }
        // Restored pins float rows up; the user keeps whatever they were on.
        self.mark_dirty(Cursor::FollowSession);
        true
    }

    /// Update the search filter. Wrapping this in a setter is important: it
    /// bumps `mutation_version`, invalidating the visible/dir-labels caches —
    /// and, since a filter change makes this a different list, sends the cursor
    /// back to the top. Owning that here rather than in each key handler is
    /// what fixed `ClearSearch`, the one of them that had forgotten to do it.
    pub(super) fn set_search_filter(&mut self, filter: Option<String>) {
        if self.search_filter != filter {
            self.search_filter = filter;
            self.mark_dirty(Cursor::Top);
        }
    }

    // =============================================================================
    // Persisted overrides
    // =============================================================================

    pub(super) fn save_overrides(&self) {
        let mut overrides = DashboardOverrides::default();
        // Pin order is presentation state, separate from whether a session is
        // pinned. Only local pids remain meaningful in this preferences file.
        let mut pinned: Vec<(u64, u32)> = self
            .flags
            .iter()
            .filter(|((host, _), flags)| host.is_local() && flags.pinned)
            .map(|((_, pid), flags)| (flags.pin_seq, *pid))
            .collect();
        pinned.sort_by_key(|(seq, _)| *seq);
        overrides.pin_order = pinned.into_iter().map(|(_, pid)| pid).collect();
        overrides.prevent_sleep = self.extra_prefs.prevent_sleep;
        overrides.sessions_layout = self.extra_prefs.sessions_layout.clone();
        overrides.default_agent = Some(self.new_session_agent.cli_subcommand().to_string());
        overrides.prefs = self.extra_prefs.clone();
        let store = self.dashboard_state.clone();
        self.persist("dashboard preferences", move || store.save(overrides));
    }

    pub(super) fn load_overrides(&mut self) {
        let Some(overrides) = self.dashboard_state.load() else {
            return;
        };
        // Loading preferences never changes host-owned flags. Restore only
        // presentation order for pins already adopted from the backend.
        for (i, pid) in overrides.pin_order.iter().enumerate() {
            if let Some(flags) = self.flags.get_mut(&(HostId::local(), *pid)) {
                flags.pin_seq = (i as u64) + 1;
            }
        }
        self.next_pin_seq = self.next_pin_seq.max(overrides.pin_order.len() as u64);
        self.extra_prefs = overrides.prefs;
        if self.extra_prefs.prevent_sleep.is_none() {
            self.extra_prefs.prevent_sleep = overrides.prevent_sleep;
        }
        if self.extra_prefs.sessions_layout.is_none() {
            self.extra_prefs.sessions_layout = overrides.sessions_layout.clone();
        }
        if let Some(v) = self.extra_prefs.prevent_sleep {
            self.prevent_sleep_enabled = v;
        }
        let host_order = hosts::resolve_order(
            &hosts::load_hosts(),
            self.extra_prefs.host_order.as_deref(),
            overrides.default_host.as_deref(),
        );
        let host_order_changed = self.extra_prefs.host_order.as_ref() != Some(&host_order)
            || overrides.default_host.is_some();
        self.extra_prefs.host_order = Some(host_order);
        let agents_missing = self.extra_prefs.agents.is_none();
        self.agent_order = prefs::resolve_agent_list(self.extra_prefs.agents.as_deref());
        if agents_missing {
            let preferred = overrides
                .default_agent
                .as_deref()
                .and_then(AgentKind::from_cli)
                .or_else(|| {
                    AgentKind::from_cli(&crate::config::Config::from_disk().launcher.default_agent)
                })
                .unwrap_or_default();
            self.agent_order =
                prefs::prefer_agent_first(std::mem::take(&mut self.agent_order), preferred);
            self.extra_prefs.agents = Some(
                self.agent_order
                    .iter()
                    .map(|(a, on)| prefs::AgentPref {
                        id: a.cli_subcommand().to_string(),
                        enabled: *on,
                    })
                    .collect(),
            );
        }
        self.new_session_agent = prefs::first_enabled_agent(&self.agent_order);
        if agents_missing || host_order_changed {
            self.save_overrides();
        }
        self.reapply_live_config();
        // Startup: nothing is selected yet, and none of these reorder the list.
        self.mark_dirty(Cursor::HoldIndex);
    }

    // =============================================================================
    // Keep-awake
    // =============================================================================

    /// Whether a session runs on the machine the dashboard runs on.
    ///
    /// Keyed on `backends[0]`'s host rather than [`HostId::is_local`]: under
    /// pooled-localhost this machine's own sessions are served by a
    /// remote-*shaped* backend tagged with the hostname, and they are still ours
    /// — they die with this machine exactly like direct-local ones.
    pub(super) fn runs_on_this_machine(&self, s: &LauncherState) -> bool {
        self.backends.first().is_some_and(|b| b.host_id() == s.host)
    }

    /// True iff at least one session **on this machine** is currently working —
    /// `Active`, `Compacting`, or `BackgroundActive`, via `is_busy`. User-idled
    /// commands have already been presented as Idle. Used
    /// to decide when to actually run caffeinate; sleep during Idle /
    /// WaitingForApproval is fine because the agent isn't
    /// working (a parked long-running dev server is deliberately not counted —
    /// see `is_busy`) and macOS just pauses the process either way.
    ///
    /// **Remote sessions never keep this machine awake.** They run in the far
    /// host's pty pool, wholly detached from this dashboard — suspending the
    /// laptop watching them costs them nothing (the attach window reconnects on
    /// wake, which is what the pool is *for*), so caffeinating a machine for work
    /// happening on another one is pure battery burn.
    pub(super) fn has_active_session(&self) -> bool {
        self.sessions
            .iter()
            .any(|s| s.status.is_busy() && self.runs_on_this_machine(s))
    }

    /// Reconcile the caffeinate subprocess with the (toggle, active-session)
    /// state. Idempotent — `enable`/`disable` no-op when already in the
    /// desired state. Called after every `reload_sessions` and on toggle.
    pub(super) fn update_sleep_inhibitor(&mut self) {
        if self.prevent_sleep_enabled && self.has_active_session() {
            self.sleep_inhibitor.enable();
        } else {
            self.sleep_inhibitor.disable();
        }
    }

    /// Flip keep-awake and persist the choice. Enabling with no inhibitor still
    /// records `true` so a later machine honours it; the inhibitor stays off
    /// and the status line names why.
    pub(super) fn toggle_prevent_sleep(&mut self) {
        let want_on = !self.prevent_sleep_enabled;
        self.prevent_sleep_enabled = want_on;
        self.extra_prefs.prevent_sleep = Some(want_on);
        self.update_sleep_inhibitor();
        self.save_overrides();
        if want_on && !crate::sleep::supported() {
            self.set_status(
                format!(
                    "Keep-awake saved, but inactive here: {}",
                    crate::sleep::missing_reason()
                ),
                true,
            );
            return;
        }
        let label = if self.prevent_sleep_enabled {
            "enabled"
        } else {
            "disabled"
        };
        let suffix = if self.prevent_sleep_enabled && !self.has_active_session() {
            " (idle — will activate when a session goes Active)"
        } else {
            ""
        };
        self.set_status(format!("Prevent sleep {label}{suffix}"), false);
    }

    // =============================================================================
    // Preference pickers: layout, default agent and host, emoji
    // =============================================================================

    /// Flip the session layout (Stacked ↔ Per-tab), persist it, and surface a
    /// status message. A spawn-time policy: this changes where *new* sessions
    /// land, not where running ones sit — the hint nudges the user to
    /// `Space e`/`Space E` (restart) to migrate existing sessions.
    pub(super) fn toggle_sessions_layout(&mut self) {
        self.sessions_layout = self.sessions_layout.toggled();
        self.extra_prefs.sessions_layout = Some(self.sessions_layout.label().to_string());
        self.save_overrides();
        self.reapply_live_config();
        self.set_status(
            format!(
                "Session layout: {} — restart sessions (Space e/E) to move existing ones",
                self.sessions_layout.label()
            ),
            false,
        );
    }

    /// Open a picker of *enabled* agents to set the persistent default for
    /// `o` / `O`. The choice is saved to the overrides file; `Ctrl-t` in the
    /// workdir picker still overrides one launch. The cursor starts on the
    /// current default.
    pub(super) fn open_default_agent_picker(&mut self) {
        let enabled: Vec<AgentKind> = self
            .agent_order
            .iter()
            .filter(|(_, on)| *on)
            .map(|(a, _)| *a)
            .collect();
        let items: Vec<PickerItem> = enabled
            .iter()
            .map(|a| {
                PickerItem::new(a.label().to_string()).with_payload(a.cli_subcommand().to_string())
            })
            .collect();
        let mut picker = Picker::new("Default backend for new sessions", items);
        if let Some(idx) = enabled.iter().position(|a| *a == self.new_session_agent) {
            picker.cursor = idx;
        }
        self.picker = Some(ActivePicker {
            picker,
            kind: PickerKind::DefaultAgent,
        });
        self.input_mode = InputMode::Picker;
    }

    /// Open the searchable emoji picker over the directory-mark editor. Every
    /// emoji (one representative per skin-tone family, courtesy of
    /// `emojis::iter`) becomes a row keyed by its CLDR name + shortcode, so the
    /// user filters by typing e.g. "rocket". The glyph itself is the row
    /// prefix; the chosen emoji rides home in `payload`. Submitting writes it
    /// into the icon field and returns to the editor (see `handle_picker_key`).
    pub(super) fn open_emoji_picker(&mut self) {
        // Only meaningful while the editor is open; guard so a stray call
        // can't strand the picker with nowhere to deliver its result.
        if self.dir_edit.is_none() {
            return;
        }
        // The row list is built once from the static `emojis` data and cached;
        // each open clones it rather than re-allocating ~2k rows.
        let picker =
            Picker::new("Emoji", emoji_picker_items()).with_placeholder("Search emoji by name…");
        self.picker = Some(ActivePicker {
            picker,
            kind: PickerKind::Emoji,
        });
        self.input_mode = InputMode::Picker;
    }

    /// The same emoji picker, opened from the **hosts panel**'s Icon field.
    /// Per-host icons are configured exactly like the workdir ones (§9), so they
    /// share the picker rather than growing a second, near-identical one; the
    /// only difference is where the result lands and which mode we return to.
    pub(super) fn open_emoji_picker_for_host(&mut self) {
        if self.host_edit.is_none() {
            return;
        }
        let picker =
            Picker::new("Emoji", emoji_picker_items()).with_placeholder("Search emoji by name…");
        self.picker = Some(ActivePicker {
            picker,
            kind: PickerKind::HostEmoji,
        });
        self.input_mode = InputMode::Picker;
    }

    /// Write the emoji `payload` of a submitted emoji-picker row into the
    /// directory-mark editor's icon field, then hand control back to the
    /// editor. No-op (beyond returning to the editor) if the dir-edit state
    /// vanished while the picker was up.
    pub(super) fn apply_emoji_pick(&mut self, emoji: &str) {
        if let Some(s) = self.dir_edit.as_mut() {
            s.custom.set_text(emoji);
            s.focus = DirEditFocus::Custom;
        }
        self.input_mode = InputMode::DirEdit;
    }

    /// The hosts-panel counterpart of [`App::apply_emoji_pick`]: drop the glyph
    /// into the selected host row's icon field and return to the panel.
    pub(super) fn apply_host_emoji_pick(&mut self, emoji: &str) {
        if let Some(state) = self.host_edit.as_mut() {
            let cursor = state.cursor;
            if let Some(r) = state.rows.get_mut(cursor) {
                r.icon.set_text(emoji);
            }
            // The picker is only reachable from inside the row editor (from the
            // Icon field, or from the list via the key that opens the editor
            // *on* it), so there is always an edit to hand the glyph back to.
            if let Some(edit) = state.edit.as_mut() {
                edit.focus = HostField::Icon;
            }
        }
        self.input_mode = InputMode::HostEdit;
    }

    // =============================================================================
    // Directory marks, recent cwds, work tabs
    // =============================================================================

    /// Seed this machine's recent-dir list from its backend (which collapses
    /// each entry to the host-canonical `~` form on the way out, so a list
    /// written by an older build is migrated on read). Only meaningful for a
    /// direct-local backend — under pooled-localhost the list lives behind the
    /// daemon and is fetched through the per-host cache like any other host's.
    pub(super) fn load_recent_cwds(&mut self) {
        if let Some(Backend::Local(local)) = self.backends.first() {
            self.recent_cwds = local.recent_dirs();
        }
    }

    pub(super) fn load_directory_marks(&mut self) {
        if let Some(d) = state::read_json::<DirectoryMarks>(&state::directory_marks_path()) {
            self.directory_marks = d.marks;
        }
    }

    fn save_directory_marks(&self) {
        let payload = DirectoryMarks {
            marks: self.directory_marks.clone(),
        };
        self.persist_json(state::directory_marks_path(), payload);
    }

    /// Seed `work_tabs` from `work-tabs.json` at startup so `w` returns to the
    /// work tab an earlier dashboard opened rather than spawning a duplicate.
    /// Seeded entries are validated lazily: [`App::live_work_tab`] checks each
    /// against a live snapshot on use and prunes any whose tab died while the
    /// dashboard was off, so a stale seed self-heals.
    pub(super) fn load_work_tabs(&mut self) {
        let entries: Vec<WorkTabEntry> =
            state::read_json(&state::work_tabs_path()).unwrap_or_default();
        self.work_tabs = entries
            .into_iter()
            .map(|e| {
                (
                    (HostId(e.host), e.cwd),
                    WorkTab {
                        tab_id: e.tab_id,
                        window_id: e.window_id,
                    },
                )
            })
            .collect();
    }

    /// Rewrite `work-tabs.json` from the in-memory map. Called whenever `w`
    /// records a new work tab or prunes a dead one.
    pub(super) fn save_work_tabs(&self) {
        let entries: Vec<WorkTabEntry> = self
            .work_tabs
            .iter()
            .map(|((host, cwd), work_tab)| WorkTabEntry {
                host: host.0.clone(),
                cwd: cwd.clone(),
                tab_id: work_tab.tab_id.clone(),
                window_id: work_tab.window_id.clone(),
            })
            .collect();
        self.persist_json(state::work_tabs_path(), entries.clone());
    }

    /// Effective `(icon, color, color_idx)` for `cwd`: the user's override
    /// when present, otherwise the deterministic default emoji + color seeded
    /// from the path. The index is needed by the popup to seed its color
    /// cursor; row rendering ignores it.
    pub(super) fn effective_dir_mark(&self, cwd: &str) -> (String, ratatui::style::Color, usize) {
        // Keyed on the repo root, so a worktree row wears its project's mark
        // (and its *default* emoji/colour, which are seeded from the path — an
        // unmarked repo would otherwise change appearance per worktree).
        let key = dir_mark_key(cwd);
        let (default_icon, default_color_idx) = format::default_dir_emoji_and_color(key);
        let Some(mark) = self.directory_marks.get(key) else {
            return (
                default_icon.to_string(),
                format::DIR_COLORS[default_color_idx].1,
                default_color_idx,
            );
        };
        let icon = if mark.icon.is_empty() {
            default_icon.to_string()
        } else {
            mark.icon.clone()
        };
        let color_idx = format::dir_color_index(&mark.color).unwrap_or(default_color_idx);
        (icon, format::DIR_COLORS[color_idx].1, color_idx)
    }

    pub(super) fn open_dir_edit(&mut self) {
        let Some(s) = self.selected_session() else {
            return;
        };
        // The editor edits the *project's* mark, so a worktree row resolves to
        // its repo root here too — otherwise `Space i` would write under a key
        // `effective_dir_mark` never reads back.
        let cwd = dir_mark_key(&s.cwd).to_string();
        let (_, _, color_idx) = self.effective_dir_mark(&cwd);
        let mut custom = self::picker::TextInput::new();
        if let Some(mark) = self.directory_marks.get(&cwd)
            && !mark.icon.is_empty()
        {
            custom.set_text(mark.icon.clone());
        }
        self.dir_edit = Some(DirEditState {
            cwd,
            color_idx,
            custom,
            focus: DirEditFocus::Custom,
        });
        self.input_mode = InputMode::DirEdit;
    }

    // =============================================================================
    // Hosts: dialling, reconciliation, the hosts panel
    // =============================================================================

    /// One [`ConnIdentity`] per host that actually gets a backend, in config
    /// order — the whole desired state the reconcile aims at. Pure, so the set
    /// that dials (and, by its absence, the set that doesn't) is unit-testable
    /// without a connection task.
    ///
    /// A host drops out here rather than being dialled and then ignored, because
    /// "no identity" is what the reconcile reads as "drop that connection":
    ///
    /// - **`local`** is reserved for the in-process backend; a host aliasing it
    ///   would have its sessions misclassified as local everywhere the
    ///   `(host, pid)` keying relies on `is_local()`.
    /// - **Suspended** (`disabled`, the panel's `c`) keeps its row, its target
    ///   and its icon but gets no connection task, no ssh and no rows — the
    ///   whole point of not making the user delete a host that is down today.
    /// - **Held down for an upgrade** (`suspended`) is the same treatment from
    ///   memory rather than from the config file, so a dashboard that dies
    ///   mid-upgrade leaves nothing behind to un-suspend.
    /// - **No target at all** is a half-typed row; there is nothing to dial.
    ///
    /// Without the `remote` feature ([`REMOTE_ENABLED`]) the list is empty: no
    /// remote connection task is ever spawned and every row is local.
    /// Pooled-localhost is deliberately *not* gated by it — it uses no ssh, is
    /// opt-in by its own config flag, and rides `backends[0]` rather than this
    /// list.
    pub(in crate::app) fn dialled_identities(
        hosts: &[hosts::HostConfig],
        suspended: &HashSet<HostId>,
    ) -> Vec<ConnIdentity> {
        if !REMOTE_ENABLED {
            return Vec::new();
        }
        hosts
            .iter()
            .filter_map(|h| {
                let host = HostId(h.label.clone());
                if host.is_local() || h.disabled || suspended.contains(&host) {
                    return None;
                }
                // A configured socket path wins over an ssh target, as it always
                // has: it names a daemon already reachable on this machine, so
                // there is no hop to make.
                let target = match (&h.socket, &h.ssh) {
                    (Some(sock), _) => HostTarget::Socket(sock.clone()),
                    (None, Some(ssh)) => HostTarget::Ssh {
                        target: ssh.clone(),
                        options: h.options.clone(),
                        clipboard: h.clipboard,
                        tower: h.tower,
                    },
                    (None, None) => return None,
                };
                Some(ConnIdentity {
                    label: h.label.clone(),
                    target,
                })
            })
            .collect()
    }

    /// Start one host's connection task. The mirror fills when its snapshot
    /// arrives; until then the host reads `Connecting` and contributes no rows,
    /// which is what the table's trailing "loading" line stands in for.
    fn dial(
        identity: &ConnIdentity,
        forwards: Vec<crate::ssh_forward::Rule>,
        fresh: bool,
    ) -> Backend {
        let host = HostId(identity.label.clone());
        let transport = match &identity.target {
            HostTarget::Socket(sock) => Transport::LocalSocket(std::path::PathBuf::from(sock)),
            HostTarget::Ssh {
                target,
                options,
                clipboard,
                tower,
            } => Transport::Ssh {
                target: target.clone(),
                // One short, OS-limit-safe local socket per host; ssh forwards
                // the remote server's socket onto it.
                local_sock: crate::state::remote_forward_sock(&host.0),
                // Verbatim: the transport splits the forwards out of them (they
                // can ride only one of its calls), and everything else reaches
                // every ssh this host takes.
                options: options.clone(),
                forwards,
                clipboard: *clipboard,
                tower: *tower,
            },
        };
        Backend::Remote(if fresh {
            RemoteBackend::connect_fresh(transport, host)
        } else {
            RemoteBackend::connect(transport, host)
        })
    }

    /// Whether any host that will actually be dialled wants the clipboard.
    ///
    /// A `socket` host counts: pooled-localhost needs no forward (the socket is
    /// already on that machine), but it does need the server *running* for the
    /// shim to find. A suspended host does not — nothing is connected to it, so
    /// nothing can ask.
    fn any_host_wants_clipboard(hosts: &[hosts::HostConfig]) -> bool {
        REMOTE_ENABLED && hosts.iter().any(|h| h.clipboard && !h.disabled)
    }

    /// Re-read the host list and bring the clipboard server in line with it.
    /// Called at startup and on every host-list change.
    pub(super) fn refresh_clipboard_server(&mut self) {
        self.clipboard_server
            .set_wanted(Self::any_host_wants_clipboard(&hosts::load_hosts()));
    }

    /// The backend for the machine the dashboard runs on — `backends[0]`, and
    /// the one entry no host edit ever rebuilds.
    ///
    /// Normally the in-process [`Backend::local`]. Under **pooled-localhost**
    /// (`[launcher] pooled = true`) it is instead a `RemoteBackend` over a
    /// `LocalSocket` to this host's own daemon, which **replaces** the local
    /// backend rather than joining it — both would read the same `sessions/` dir
    /// and `collect_sessions` doesn't dedup, so every row would appear twice.
    /// That one substitution is what closes the on-server-zellij attach gap
    /// (§10.1): every session then starts in the pool, so a zellij pane and a
    /// laptop dashboard are both just attach clients, and a session survives the
    /// zellij server and the seat logout.
    ///
    /// The pooled arm bootstraps the daemon first (`daemon ensure`, idempotent
    /// and self-daemonizing) so the very first connect finds it listening; if
    /// the server binary isn't installed we fall back to the direct-local
    /// backend rather than leaving the user with an empty dashboard.
    fn this_machine_backend() -> Backend {
        // A test never starts this machine's real daemon and Tower, whatever
        // the developer's `config.toml` says.
        if cfg!(test) || !crate::config::get().launcher.pooled {
            return Backend::local();
        }
        if let Err(e) = ensure_local_daemon() {
            tracing::warn!("pooled mode requested but the local daemon is unavailable: {e}");
            return Backend::local();
        }
        // A hostname-based id, since "local" is reserved for the in-process
        // backend and `is_local()` gates behaviour that no longer applies (these
        // sessions *are* pooled, so they detach, reattach, and can be stolen).
        let host = HostId(local_host_label());
        Backend::Remote(RemoteBackend::connect_this_machine(
            state::server_sock_path(),
            host,
        ))
    }

    /// Bring the live backends in line with the current `hosts.json`. Called
    /// after the hosts panel mutates and around an upgrade's suspension.
    fn reconcile_backends(&mut self) {
        let hosts = hosts::load_hosts();
        self.reconcile_backends_from(&hosts, None);
    }

    /// Bring the live backends in line with `hosts` **one host at a time**: dial
    /// the hosts that are new or whose [`ConnIdentity`] moved, drop the ones that
    /// left, and carry every other host's backend across untouched — its
    /// connection task, its mirror, its rows, its reconnect epoch and all.
    ///
    /// This used to rebuild the whole set, which meant editing *one* host
    /// dropped every connection and re-dialled every box: a multi-second storm
    /// for a one-character change, during which the table lost every remote row
    /// it had and said it was loading from all of them. The dashboard is a union
    /// of independent per-host mirrors, so a host that was not edited has no
    /// reason to take part — and one that reconnects alone leaves the others'
    /// rows on screen, with the trailing "loading" line naming only the host
    /// actually still dialing (`draw::connecting_row_label`).
    ///
    /// `backends[0]` is this machine and is never touched here: rebuilding it
    /// would restart the local watcher (or, under pooled-localhost, re-`ensure`
    /// the daemon and drop its socket) over an edit to some unrelated remote.
    ///
    /// Takes the configs rather than re-reading the file, so the caller that
    /// just wrote them reconciles against exactly what it wrote.
    fn reconcile_backends_from(&mut self, hosts: &[hosts::HostConfig], fresh: Option<&HostId>) {
        // Before the dials, so the server is already listening when the first
        // connect asks ssh to forward onto its socket. Order is not actually
        // load-bearing — ssh binds the remote end whether or not the local socket
        // exists yet, and a request arriving in a gap costs one delegated paste —
        // but there is no reason to leave the gap open.
        self.clipboard_server
            .set_wanted(Self::any_host_wants_clipboard(hosts));
        // Icons are display-only and belong to every configured host, suspended
        // ones included, so they are re-derived wholesale rather than reconciled.
        self.host_icons = Self::host_icons_from(hosts);
        self.host_shell_commands = hosts
            .iter()
            .filter(|h| h.socket.is_none() && h.ssh.is_some())
            .filter_map(|h| {
                let command = h.shell_command.as_ref().filter(|c| !c.trim().is_empty())?;
                Some((HostId(h.label.clone()), command.clone()))
            })
            .collect();
        let want = Self::dialled_identities(hosts, &self.upgrading);
        let plan = Self::plan_reconcile(&self.backend_identities, &want);
        // Lift the live remotes out into claimable slots. Draining from index 1
        // is what leaves this machine's backend in place.
        let live_ids = std::mem::take(&mut self.backend_identities);
        let mut live: Vec<Option<Backend>> = self.backends.drain(1..).map(Some).collect();
        // Retired owners must yield their forward specs before a renamed or
        // reconfigured host starts dialing the same shared SSH master.
        for (i, backend) in live.iter().enumerate() {
            if !plan.contains(&Some(i))
                && let Some(Backend::Remote(remote)) = backend
            {
                remote.retire();
            }
        }
        for (identity, slot) in want.iter().zip(&plan) {
            let backend = slot.and_then(|i| live[i].take()).unwrap_or_else(|| {
                Self::dial(
                    identity,
                    hosts
                        .iter()
                        .find(|h| h.label == identity.label)
                        .map(|h| h.forwards.clone())
                        .unwrap_or_default(),
                    fresh.is_some_and(|host| host.0 == identity.label),
                )
            });
            if let Backend::Remote(remote) = &backend
                && let Some(host) = hosts.iter().find(|h| h.label == identity.label)
                && let Some(manager) = &remote.forwards
            {
                manager.configure(host.forwards.clone());
            }
            self.backends.push(backend);
        }
        // Whatever no wanted host claimed is a connection that is going away:
        // the host was deleted, suspended, or re-targeted. Its per-host caches go
        // with it — a fresh backend for the same label starts its reconnect
        // epoch back at 0, so a stale entry would swallow that host's next
        // reconnect edge (and with it the auto-reattach sweep, §7), and a cached
        // recent-dirs list describes the machine we were dialing before.
        for (identity, backend) in live_ids.iter().zip(&live) {
            if backend.is_some() {
                let host = HostId(identity.label.clone());
                self.invalidate_recent_dirs(&host);
                if matches!(self.picker.as_ref().map(|p| &p.kind), Some(PickerKind::Workdir {host: current, ..}) if current == &host)
                {
                    self.workdir_generation = self.workdir_generation.wrapping_add(1);
                    self.workdir_completion = None;
                }
                self.resume_cache.remove(&host);
                self.reconnect_epochs.remove(&host);
            }
        }
        // Removed backends were retired before dialing their replacements,
        // including those still held by an in-flight RPC worker.
        drop(live);
        self.backend_identities = want;
        // Cheap and idempotent for a carried-over backend: `subscribe` hands back
        // clones of the same signal handles it minted the first time.
        self.backend_events = self.backends.iter_mut().map(Backend::subscribe).collect();
        // The rows themselves arrive on the next reload, which re-anchors then.
        self.mark_dirty(Cursor::HoldIndex);
    }

    /// For each wanted host, the index of the live backend that already dials it
    /// — or `None` where one has to be dialled now. A live index that no wanted
    /// host claims is a connection to drop.
    ///
    /// Matching is by identity rather than by label, so a re-targeted host is a
    /// drop *and* a dial rather than a silent carry-over, and each live entry is
    /// claimed at most once, so two rows sharing a label can't both inherit the
    /// same connection. Pure, so the whole reconcile decision is unit-testable
    /// without a connection task.
    pub(in crate::app) fn plan_reconcile(
        live: &[ConnIdentity],
        want: &[ConnIdentity],
    ) -> Vec<Option<usize>> {
        let mut claimed = vec![false; live.len()];
        want.iter()
            .map(|w| {
                let found = live
                    .iter()
                    .enumerate()
                    .position(|(i, l)| !claimed[i] && l == w)?;
                claimed[found] = true;
                Some(found)
            })
            .collect()
    }

    pub(super) fn open_host_edit(&mut self) {
        self.open_host_edit_from(hosts::load_hosts());
    }

    fn open_host_edit_from(&mut self, mut configs: Vec<hosts::HostConfig>) {
        for config in &mut configs {
            config.migrate_forwards();
        }
        let order = hosts::resolve_order(&configs, self.extra_prefs.host_order.as_deref(), None);
        let mut rows = configs
            .into_iter()
            .map(|h| HostRow {
                is_socket: h.socket.is_some(),
                target: picker::TextInput::with_text(h.socket.or(h.ssh).unwrap_or_default()),
                icon: picker::TextInput::with_text(h.icon.unwrap_or_default()),
                disabled: h.disabled,
                clipboard: h.clipboard,
                tower: h.tower,
                // Quote argv values so spaces survive reopening the editor.
                options: picker::TextInput::with_text(shell_words::join(h.options)),
                shell_command: picker::TextInput::with_text(h.shell_command.unwrap_or_default()),
                forwards: h.forwards,
                label: picker::TextInput::with_text(h.label),
                ..HostRow::default()
            })
            .collect::<Vec<_>>();
        rows.insert(
            0,
            HostRow {
                is_local: true,
                tower: matches!(self.backends.first(), Some(Backend::Remote(remote)) if remote.tower_enabled()),
                label: picker::TextInput::with_text("localhost"),
                shell_command: picker::TextInput::with_text(
                    self.extra_prefs
                        .local_shell_command
                        .clone()
                        .unwrap_or_default(),
                ),
                ..HostRow::default()
            },
        );
        rows.sort_by_key(|r| {
            order
                .iter()
                .position(|h| h == &r.host().0)
                .unwrap_or(usize::MAX)
        });
        self.extra_prefs.host_order = Some(order);
        self.host_edit = Some(HostEditState {
            message: None,
            cursor: 0,
            view: host_edit::HostView::List,
            detail_scroll: 0,
            detail_rows: 0,
            edit: None,
            log_view: None,
            forward_view: None,
            rows,
        });
        self.input_mode = InputMode::HostEdit;
        self.refresh_host_codex_settings();
    }

    /// Refresh landed host settings without overwriting an edit in progress.
    pub(super) fn refresh_host_codex_settings(&mut self) {
        let Some(panel) = self.host_edit.as_ref() else {
            return;
        };
        let values: Vec<_> = panel
            .rows
            .iter()
            .map(|row| {
                let backend = if row.is_local {
                    self.backends.first()
                } else {
                    self.backend_for(&row.host())
                };
                backend.and_then(|backend| {
                    backend.poll_codex_config();
                    backend.codex_config()
                })
            })
            .collect();
        let panel = self.host_edit.as_mut().unwrap();
        for (i, value) in values.into_iter().enumerate() {
            if panel.edit.is_some() && panel.cursor == i {
                continue;
            }
            let row = &mut panel.rows[i];
            match value {
                Some(Ok(config)) => {
                    row.codex_endpoint.set_text(config.endpoint.clone());
                    row.codex = Some(config);
                    row.codex_error = None;
                }
                Some(Err(error)) => {
                    row.codex = None;
                    row.codex_error = Some(error);
                }
                None => {
                    row.codex = None;
                    row.codex_error = Some("loading; host must be connected".into());
                }
            }
        }
    }

    /// One host's connection log, flattened to one item per **physical** line.
    ///
    /// Flattened here rather than at render time because the scroll offset and
    /// the renderer have to count in the same unit, and entries are not
    /// uniformly one line: the text this view exists to show — a host's refusal,
    /// quoted whole — is routinely a paragraph. The age rides only the first
    /// line of an entry, so a wrapped block reads as one event.
    pub(super) fn host_log_lines(&self, host: &HostId) -> Vec<HostLogLine> {
        let Some(backend) = self.backend_for(host) else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut out = Vec::new();
        for entry in backend.conn_log() {
            let age = now.saturating_duration_since(entry.at).as_secs();
            for (i, text) in entry.text.lines().enumerate() {
                out.push(HostLogLine {
                    age: (i == 0).then(|| format::format_log_age(age)),
                    error: entry.error,
                    text: text.to_string(),
                });
            }
        }
        out
    }

    /// Persist the panel's host rows **without closing the panel** (§9), and
    /// reconnect exactly the hosts whose connection actually changed.
    ///
    /// The old flow staged every edit behind a separate `s` Save, which was one
    /// more thing to forget — and, worse, meant a freshly added host showed no
    /// connection state until you'd saved and reopened. Now every mutation
    /// persists as it happens (add, edit-commit, confirmed remove), so the
    /// panel's live conn-state column animates the new host connecting in place.
    ///
    /// What made that unpleasant was the blast radius: committing a row rebuilt
    /// *every* backend, so changing one host's target — or an emoji — dropped
    /// every connection task and re-dialled every box. The scope is now
    /// per-host, in [`Self::reconcile_backends_from`], which is also what keeps
    /// an edit to one host from blanking the rows of the others.
    pub(super) fn apply_host_edits(&mut self) {
        self.apply_host_edits_with_reconnect(None);
    }

    pub(super) fn apply_host_edits_with_reconnect(&mut self, fresh: Option<&HostId>) {
        let Some(state) = self.host_edit.as_mut() else {
            return;
        };
        let configs: Vec<hosts::HostConfig> = state
            .rows
            .iter_mut()
            .filter_map(|row| {
                let config = row.config()?;
                row.options.set_text(shell_words::join(&config.options));
                row.forwards = config.forwards.clone();
                Some(config)
            })
            .collect();
        self.extra_prefs.host_order = Some(state.host_order());
        self.extra_prefs.local_shell_command = state
            .rows
            .iter()
            .find(|row| row.is_local)
            .and_then(HostRow::work_tab_command);
        self.save_overrides();
        hosts::save_hosts(&configs);
        self.reconcile_backends_from(&configs, fresh);
    }

    /// The per-host emoji for the icon column. A suspended host keeps its icon —
    /// it keeps its panel row, and the icon is how that row is recognised — so
    /// this reads every configured host, not just the dialled ones. Pure.
    fn host_icons_from(hosts: &[hosts::HostConfig]) -> HashMap<HostId, String> {
        hosts
            .iter()
            .filter_map(|h| {
                let icon = h.icon.as_ref().filter(|i| !i.trim().is_empty())?;
                let host = HostId(h.label.clone());
                (!host.is_local()).then_some((host, icon.clone()))
            })
            .collect()
    }

    /// Close the hosts panel. Edits are already persisted (see
    /// [`App::apply_host_edits`]), so this is just "I'm done looking".
    pub(super) fn close_host_edit(&mut self) {
        self.host_edit = None;
        self.input_mode = InputMode::Normal;
    }

    pub(super) fn commit_dir_edit(&mut self) {
        let Some(state) = self.dir_edit.take() else {
            return;
        };
        let icon = state.custom.text().trim().to_string();
        let color = format::DIR_COLORS[state.color_idx].0.to_string();
        self.directory_marks
            .insert(state.cwd, DirectoryMark { icon, color });
        self.save_directory_marks();
        // No mark_dirty: directory marks affect rendering only (icon column),
        // not visible_sessions filtering or sort order.
        self.input_mode = InputMode::Normal;
    }

    pub(super) fn reset_dir_edit(&mut self) {
        let Some(cwd) = self.dir_edit.as_ref().map(|s| s.cwd.clone()) else {
            return;
        };
        if self.directory_marks.remove(&cwd).is_some() {
            self.save_directory_marks();
        }
        let (_, _, color_idx) = self.effective_dir_mark(&cwd);
        if let Some(s) = self.dir_edit.as_mut() {
            s.color_idx = color_idx;
            s.custom.clear();
            s.focus = DirEditFocus::Custom;
        }
    }

    pub(super) fn cancel_dir_edit(&mut self) {
        self.dir_edit = None;
        self.input_mode = InputMode::Normal;
    }

    // =============================================================================
    // The session snapshot, crash recovery, recent cwds
    // =============================================================================

    /// Snapshot every currently-alive session that has the metadata needed to
    /// restart it. Called after every `reload_sessions`; removed entirely on
    /// clean exit by `cleanup_dashboard`. Skips the disk write when the
    /// snapshot hasn't changed since the last call — most fs-event reloads
    /// (status flips, prompt updates) don't touch the snapshotted fields.
    pub(super) fn save_session_snapshot(&self) {
        let sessions: Vec<SessionSnapshotEntry> = self
            .sessions
            .iter()
            .filter_map(|s| {
                // Only direct-local sessions are worth snapshotting. A session
                // on another host — or a pooled one on this machine — outlives
                // the dashboard by construction: it keeps running in its pool
                // and simply reappears on reconnect, so "recovering" it would
                // mean resuming a session that never stopped. (Which is also
                // why crash recovery is inert under pooled-localhost, and
                // rightly so.)
                if !s.host.is_local() {
                    return None;
                }
                let window_id = self.window_id_for_session(s)?;
                let session_id = self.index_of(s).live_session_id(s)?.to_string();
                Some(SessionSnapshotEntry {
                    agent: s.agent,
                    launcher_pid: s.launcher_pid,
                    child_pid: s.child_pid.unwrap_or(s.launcher_pid),
                    window_id,
                    cwd: s.cwd.clone(),
                    session_id,
                    flags: self.flags_of(&flag_key(s)),
                })
            })
            .collect();
        if self.last_snapshot.borrow().as_ref() == Some(&sessions) {
            return;
        }
        self.persist_json(state::dashboard_sessions_snapshot_path(), sessions.clone());
        *self.last_snapshot.borrow_mut() = Some(sessions);
    }

    /// Pop a queued confirmation that asks the user to restart sessions
    /// missing from the previous run. `specs` is pre-filtered to entries whose
    /// launcher pid is no longer alive; an empty list is a no-op.
    pub(super) fn prompt_restart_missing(&mut self, specs: Vec<RestartSpec>) {
        if specs.is_empty() {
            return;
        }
        let n = specs.len();
        let noun = plural_sessions(n);
        self.confirm_restart_all(
            specs,
            format!("Previous dashboard exited with {n} live {noun}. Restart them?"),
        );
    }

    fn save_recent_cwds(&self) {
        let recent = state::RecentCwds {
            cwds: self.recent_cwds.clone(),
        };
        self.persist_json(state::recent_cwds_path(), recent);
    }

    /// Push `cwd` onto the recent-cwds list (most-recent first). Deduplicates
    /// and caps at `RECENT_CWDS_MAX`. Persists after each update.
    pub(super) fn push_recent_cwd(&mut self, cwd: &str) {
        if cwd.is_empty() {
            return;
        }
        let cwd = cwd.trim_end_matches('/').to_string();
        self.recent_cwds.retain(|c| c.trim_end_matches('/') != cwd);
        self.recent_cwds.insert(0, cwd);
        let max = crate::config::get().launcher.max_recent_cwds;
        if self.recent_cwds.len() > max {
            self.recent_cwds.truncate(max);
        }
        self.save_recent_cwds();
    }

    // =============================================================================
    // The window -> tab cache
    // =============================================================================

    /// Session windows whose `tab_id` isn't in `window_tab_cache` yet — the run
    /// loop snapshots the terminal only when this is non-empty (a new session
    /// appeared, or a moved window was invalidated), so a warm cache costs
    /// nothing. Resolved through `window_id_for_session`: a local session yields
    /// its own window, a remote *attached* one yields its local `ssh attach`
    /// window (§8); a remote session we aren't attached to has no local window
    /// and contributes nothing.
    pub(super) fn unresolved_local_tab_windows(&self) -> Vec<WindowId> {
        self.sessions
            .iter()
            .filter_map(|s| self.window_id_for_session(s))
            .filter(|w| !self.window_tab_cache.contains_key(w))
            .collect()
    }

    /// Replace the window→tab cache with a fresh snapshot. Authoritative, so it
    /// also picks up windows that moved tabs and drops closed ones.
    pub(super) fn refresh_tab_cache(&mut self, tabs: &[crate::terminal::Tab]) {
        self.window_tab_cache = crate::terminal::window_tab_map(tabs);
    }

    /// Title stamped on a `(host, cwd)` work tab: the cwd's basename, prefixed
    /// with the host's icon in brackets (`[🖥️] proj`) for every host but this
    /// machine. The prefix is the only way the host reaches the tab bar — a work
    /// tab is spawned with an explicit tab title, and on both backends an
    /// explicit title permanently overrides the follow-the-active-window's-title
    /// default, so the `[hostname]` an ssh login shell emits over OSC 0/2
    /// updates the *window* title and can never reach the *tab* label. It is the
    /// emoji rather than the label for the same reason the table's host column
    /// is ([`App::host_icon`]): a tab bar has a handful of cells per tab, and
    /// one glyph the eye already associates with the host beats six characters
    /// of `box:` eaten out of the basename. The brackets are what keep it
    /// reading as a prefix — an emoji and a word separated by one space run
    /// together at tab-bar size.
    ///
    /// Keeping the title static rather than letting ssh own it is deliberate:
    /// [`App::live_work_tab`] validates a recorded tab by requiring this exact
    /// title, which is one of the three checks that defeat zellij's recycled tab
    /// ids. Hence it takes the work-tab map key's two halves and nothing else —
    /// the spawn and the validation can't derive different answers. Changing a
    /// host's icon in the hosts panel *does* invalidate its open work tabs: the
    /// recorded ones fail the title check, are pruned, and the next `w` spawns a
    /// fresh tab wearing the new icon — the same self-healing path a pre-icon
    /// `work-tabs.json` entry takes.
    ///
    /// A pooled-localhost host is iconed too (its `HostId` is the machine's
    /// hostname, not `local`): its `w` opens an in-process shell, but such a
    /// dashboard is federating other hosts as well, so marking every host
    /// uniformly beats leaving exactly one of them unmarked.
    ///
    /// A worktree cwd is titled `<repo>@<worktree>`: the map stays keyed on the
    /// real cwd, so each worktree gets its own shell rather than sharing the
    /// checkout's — they are different branches, and a test run in the wrong one
    /// is worse than an extra tab — and the title is what keeps the tab bar
    /// readable once two of them are open.
    pub(super) fn work_tab_title(&self, host: &HostId, cwd: &str) -> String {
        let base = display_basename(cwd);
        if host.is_local() {
            base.into_owned()
        } else {
            format!("[{}] {base}", self.host_icon(host))
        }
    }

    /// The recorded work tab for `(host, cwd)`, validated against the live tab
    /// tree in `tabs`. The tab must still exist, still carry the title the spawn
    /// stamped on it ([`App::work_tab_title`]), and — when a window id was
    /// recorded — still contain that window: zellij recycles a closed highest
    /// tab's id (its tab counter is max-plus-one over live tabs), so an id +
    /// title match alone
    /// could send `w` into an unrelated tab that inherited the number and was
    /// renamed to the same basename. zellij pane ids never recycle, so the
    /// window-in-tab check pins the identity. An entry with no window id (seeded
    /// from a pre-window-id `work-tabs.json`) falls back to the id + title check.
    /// A failed check prunes the entry and returns `None`, so the caller falls
    /// through to spawning a fresh work tab.
    #[cfg(test)]
    pub(super) fn live_work_tab(
        &mut self,
        key: &(HostId, String),
        tabs: &[crate::terminal::Tab],
    ) -> Option<TabId> {
        let expected = self.work_tab_title(&key.0, &key.1);
        let work_tab = self.work_tabs.get(key)?;
        let alive = work_tab.is_live(tabs, &expected);
        if alive {
            Some(work_tab.tab_id.clone())
        } else {
            // In-memory prune only; the `w` handler persists the map (including
            // this removal) once it has resolved, so `live_work_tab` stays a
            // side-effect-free query as far as disk is concerned.
            self.work_tabs.remove(key);
            None
        }
    }

    /// Stamp each session's (display-only) `tab_id` from the cache, resolving the
    /// local window via `window_id_for_session` (own window for local, attach
    /// window for an attached remote). `reload_sessions` rebuilds sessions from
    /// disk with `tab_id == None` (the launcher no longer resolves it), so this
    /// runs after every reload. Resolve in one immutable pass before the mutable
    /// assignment so the cache read and the session write don't alias `self`.
    pub(super) fn fill_tab_ids_from_cache(&mut self) {
        let tabs: Vec<Option<TabId>> = self
            .sessions
            .iter()
            .map(|s| {
                self.window_id_for_session(s)
                    .and_then(|w| self.window_tab_cache.get(&w).cloned())
            })
            .collect();
        for (s, tab) in self.sessions.iter_mut().zip(tabs) {
            s.tab_id = tab;
        }
    }

    // =============================================================================
    // Reloading the session list
    // =============================================================================

    pub(super) fn reload_sessions(&mut self) {
        // Remember which session was selected so re-sorting (e.g. a new
        // notification bumping another row above it) doesn't yank focus onto
        // a different session just because the row index stayed the same.
        let prior_selected_key = self.selected_key();
        let prev_status: HashMap<FlagKey, SessionStatus> = self
            .sessions
            .iter()
            .map(|s| (flag_key(s), s.status.clone()))
            .collect();

        let fresh = self.collect_sessions();
        // Keep the pre-reload rows so a departed one (its state file vanished —
        // crash / SIGKILL, not a clean kill) can have its held pane reaped: on a
        // floating-sessions backend the exited pane is an invisible leak. A no-op
        // on kitty (`reap_departed_windows` returns nothing there).
        let prev_sessions = std::mem::replace(&mut self.sessions, fresh);
        // Invalidate **after** the swap, never before. `mark_dirty` doesn't just
        // bump the version any more — every cursor policy *reads* the visible
        // order, so calling it while `self.sessions` still held the old rows
        // recomputed the pre-reload index list and re-cached it under the
        // post-reload version. Nothing then recomputed it (a plain reload with no
        // status transition bumps nothing else), so the frame below indexed the
        // new, shorter `sessions` with old indices and panicked.
        //
        // The one site that re-anchors by hand rather than through a `Cursor`:
        // the restore at the end of this function has priority rules a cursor
        // can't express — a just-spawned session claims the selection over the
        // prior one (`pending_focus_window`).
        self.mark_dirty(Cursor::HoldIndex);
        let reaped = self.reap_departed_windows(&prev_sessions);
        self.reap_window_queue.extend(reaped);
        self.session_indexes = self.refresh_session_indexes();
        // Adopt persisted flags for all hosts, including direct-local rows.
        self.adopt_host_flags();
        // Forget attach expectations for sessions their host no longer reports,
        // then queue reattaches for any host that just came back (§7).
        let live_bindings: HashSet<bindings::BindingKey> = self
            .sessions
            .iter()
            .filter_map(|s| {
                Some(bindings::BindingKey {
                    host: s.host.clone(),
                    token: s.binding_token()?.to_string(),
                })
            })
            .collect();
        let reconnecting: HashSet<_> = self
            .backends
            .iter()
            .filter_map(|backend| {
                if let Backend::Remote(remote) = backend
                    && remote.ssh_tower().is_some()
                    && !remote.tower_reported()
                {
                    return Some(backend.host_id());
                }
                None
            })
            .collect();
        self.window_bindings.retain_expected(|binding| {
            live_bindings.contains(binding) || reconnecting.contains(&binding.host)
        });
        self.sweep_reconnected_hosts();
        // Bring a just-failed launch's held window to the foreground exactly
        // once — on the transition into `FailedToStart`. The run loop drains and
        // focuses (the launcher can't focus its own window). Computed before the
        // `extend` so the immutable resolve doesn't overlap the mutable push.
        let newly_failed = self.newly_failed_windows(&prev_status, &self.sessions);
        self.failed_launch_focus_queue.extend(newly_failed);
        // Status flips on the selected session usually mean the previewed
        // terminal just changed (assistant turn ended, approval popped,
        // /compact landed). Force a fetch so the preview reflects the new
        // state instead of waiting for the next selection move or focus
        // event.
        if let Some(key) = &prior_selected_key {
            let new_status = self
                .sessions
                .iter()
                .find(|s| matches_key(s, key))
                .map(|s| &s.status);
            if let (Some(new), Some(old)) = (new_status, prev_status.get(key))
                && new != old
            {
                self.request_preview_refresh();
            }
        }
        // Assign stable random names to new sessions (host-qualified so two
        // hosts' same-pid sessions don't share one fallback name).
        for s in &self.sessions {
            self.random_names
                .entry(flag_key(s))
                .or_insert_with(|| random_session_name(s.launcher_pid));
        }
        // Re-adopt status flags carried over from a restart now that the
        // relaunched sessions may have appeared under their new pids.
        self.apply_pending_flag_restores();
        // Drop flag / random-name entries for gone sessions.
        let alive_keys: HashSet<FlagKey> = self.sessions.iter().map(flag_key).collect();
        self.random_names.retain(|key, _| alive_keys.contains(key));
        self.flags.retain(|key, _| alive_keys.contains(key));
        // Reconcile sleep inhibition with the new session set: a freshly
        // active session needs to spin caffeinate up; the last active one
        // returning to Idle needs to spin it down.
        self.update_sleep_inhibitor();
        // Refresh the on-disk window→(host, pid, token) projection the external
        // bell keybind and the next startup seed read (§6). Done here, before
        // the early-returning selection block below, so it always runs.
        self.write_window_bindings_file();
        // Drop a pending-focus target the spawned launcher never claimed (it died
        // before writing a state file): otherwise, after a kitty restart reissues
        // small window ids, a later unrelated session could match it and get
        // selection-yanked once. Done before `visible` borrows `self`.
        if self
            .pending_focus_window
            .as_ref()
            .is_some_and(|(_, set_at)| set_at.elapsed() > PENDING_FOCUS_MAX_AGE)
        {
            self.pending_focus_window = None;
        }
        let visible = self.visible_sessions();
        if let Some((target_wid, _)) = self.pending_focus_window.clone()
            && let Some(idx) = visible
                .iter()
                .position(|s| self.window_id_for_session(s).as_ref() == Some(&target_wid))
        {
            self.table_state.select(Some(idx));
            self.pending_focus_window = None;
            self.reconcile_launches(Instant::now());
            return;
        }
        if let Some(key) = &prior_selected_key
            && let Some(idx) = visible.iter().position(|s| matches_key(s, key))
        {
            self.table_state.select(Some(idx));
            self.reconcile_launches(Instant::now());
            return;
        }
        self.clamp_selection();
        self.reconcile_launches(Instant::now());
    }

    // =============================================================================
    // The visible-row projection
    // =============================================================================

    /// Run `f` over the cached visible-row indices without materializing a
    /// `Vec<&LauncherState>`. The index list is recomputed only when
    /// `mutation_version` advances. Per-tick accessors that need just a count or
    /// a single row (`visible_len`, `nth_visible`) go through here so they don't
    /// allocate a temporary Vec of references on every call.
    fn with_visible_indices<R>(&self, f: impl FnOnce(&[usize]) -> R) -> R {
        let version = self.mutation_version;
        {
            let cache = self.cached_visible.borrow();
            if let Some((cached_v, indices)) = cache.as_ref()
                && *cached_v == version
            {
                return f(indices);
            }
        }
        let indices = self.compute_visible_indices();
        let r = f(&indices);
        *self.cached_visible.borrow_mut() = Some((version, indices));
        r
    }

    pub(super) fn visible_sessions(&self) -> Vec<&LauncherState> {
        self.with_visible_indices(|indices| indices.iter().map(|&i| &self.sessions[i]).collect())
    }

    /// Number of visible rows. Cheaper than `visible_sessions().len()` — no
    /// `Vec<&LauncherState>` is built just to count.
    pub(super) fn visible_len(&self) -> usize {
        self.with_visible_indices(<[usize]>::len)
    }

    /// The `i`-th visible session, or `None` if out of range. Cheaper than
    /// `visible_sessions().get(i)` — indexes the cached list directly without
    /// allocating the reference Vec.
    pub(super) fn nth_visible(&self, i: usize) -> Option<&LauncherState> {
        let idx = self.with_visible_indices(|indices| indices.get(i).copied())?;
        Some(&self.sessions[idx])
    }

    /// Map a screen row (a mouse event's `row`) to the table row it
    /// lands on, or `None` for chrome or empty space.
    /// `draw_table` uses a top border and a header, so data starts two rows
    /// below the rect's top. Both the scroll offset and the hit map use the
    /// rendered order, which includes pending launches between real sessions.
    pub(in crate::app) fn table_row_at(
        &self,
        screen_row: u16,
        table_rect: Rect,
    ) -> Option<launch::TableRow> {
        // Top border (1) + header (1) rows above the first data row.
        const CHROME_ROWS: u16 = 2;
        let first_row_y = table_rect.y + CHROME_ROWS;
        if screen_row < first_row_y || screen_row >= table_rect.bottom() {
            return None;
        }
        let idx = self.table_state.offset() + (screen_row - first_row_y) as usize;
        self.table_rows.get(idx).cloned()
    }

    fn compute_visible_indices(&self) -> Vec<usize> {
        let query = self.search_filter.as_deref().filter(|q| !q.is_empty());
        let mut indices: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| !self.launches.awaiting_window(s))
            .filter(|(_, s)| match query {
                None => true,
                Some(q) => {
                    contains_ci(&s.cwd, q)
                        || s.last_prompt
                            .as_deref()
                            .is_some_and(|p| contains_ci(last_prompt_text(p), q))
                        || contains_ci(s.status_label(), q)
                        // Match the same name the table shows, including
                        // launcher titles, auto-titles and generated fallbacks.
                        || contains_ci(
                            &format::session_display_name(s, self.index_of(s), &self.random_names),
                            q,
                        )
                }
            })
            .map(|(i, _)| i)
            .collect();
        // Rows with equal rank and timestamp break the tie on row identity:
        // local before remote, then host name, then launcher pid. Arrival order
        // is no tie-breaker — snapshot and remote rows come out of maps, so it
        // can shuffle between refreshes and make equal rows swap places.
        indices.sort_by_cached_key(|&i| {
            let s = &self.sessions[i];
            (
                session_sort_key(
                    &s.status,
                    self.flags_of(&flag_key(s)),
                    self.is_detached_row(s),
                    s.updated_at,
                    s.active_since,
                ),
                !s.host.is_local(),
                flag_key(s),
            )
        });
        indices
    }

    /// Live sessions across every backend, each tagged with its host so per-row
    /// keying can tell a remote pid from a local one. `backends[0]` (local)
    /// comes first, so a recycled-pid collision resolves in favour of local.
    fn collect_sessions(&self) -> Vec<LauncherState> {
        let mut out = Vec::new();
        for backend in &self.backends {
            let host = backend.host_id();
            for mut s in backend.list_sessions() {
                s.host = host.clone();
                tasks::apply_idle_commands(&mut s, &self.extra_prefs.task_rules);
                // Drop rows this dashboard could only stare at — see
                // `is_actionable_row`. Filtered here, at the single point every
                // row enters the dashboard, so nothing downstream has to know.
                if self.is_actionable_row(&s) {
                    out.push(s);
                }
            }
        }
        out
    }

    /// Refresh each backend's session-name index, keyed **by host**.
    ///
    /// Deliberately not merged (§3): the shards map bare pids to names and
    /// session ids, so unioning them made a remote pid that happened to match a
    /// local one hand the local row the remote's identity — which then flowed
    /// straight into restart, fork, and crash recovery. Keeping them separate
    /// makes the collision unrepresentable rather than merely unlikely.
    fn refresh_session_indexes(&mut self) -> HashMap<HostId, SessionIndex> {
        self.backends
            .iter_mut()
            .map(|b| (b.host_id(), b.session_index()))
            .collect()
    }

    // =============================================================================
    // Lookups by index, key and host
    // =============================================================================

    /// The session-name index for `host` — the only correct way to read one,
    /// since an index is meaningful solely against its own host's pids. An
    /// unknown host yields a shared empty index, which degrades to "no cached
    /// name", never to another host's.
    pub(super) fn index_for(&self, host: &HostId) -> &SessionIndex {
        static EMPTY: OnceLock<SessionIndex> = OnceLock::new();
        self.session_indexes
            .get(host)
            .unwrap_or_else(|| EMPTY.get_or_init(SessionIndex::default))
    }

    /// The index for a session's own host — the common case, spelled once.
    pub(super) fn index_of(&self, s: &LauncherState) -> &SessionIndex {
        self.index_for(&s.host)
    }

    /// The backend that owns `host`, or `None` when no such host is configured.
    ///
    /// Deliberately not a fallback to `backends[0]` (§9's one correctness-grade
    /// leak): a row carrying a `HostId` for a host that has since been removed
    /// would silently target *localhost* instead — a kill or an open aimed at
    /// the wrong machine. Callers surface the miss; there is no safe guess.
    pub(super) fn backend_for(&self, host: &HostId) -> Option<&Backend> {
        self.backends.iter().find(|b| &b.host_id() == host)
    }

    /// Remote hosts bucketed by how usable each one is right now — the header's
    /// whole connection surface. A disconnected host clears its mirror (no
    /// rows), so this is the only place its state shows outside the hosts panel,
    /// and per-host detail (including a `Failed` reason) deliberately stays one
    /// `Space h` away so the header is glanceable at any host count (§9).
    ///
    /// Every remote host lands in exactly one bucket, so an all-zero tally means
    /// "no remote hosts at all" — which is what the header hides its whole host
    /// cluster (default host included) on.
    pub(super) fn remote_host_tally(&self) -> HostTally {
        let mut tally = HostTally::default();
        // backends[0] is this machine; it is never "unreachable".
        for backend in self.backends.iter().skip(1) {
            match backend.conn_state() {
                ConnState::Connected => tally.good += 1,
                // Reachable but unusable, with a diagnosis behind it.
                ConnState::Failed(_) => tally.error += 1,
                // Link dropped — the reconnect loop is on it.
                ConnState::Disconnected => tally.down += 1,
                // Not up *yet*: nothing has gone wrong, so this is the one
                // bucket the header animates rather than counts.
                ConnState::Connecting => tally.connecting += 1,
            }
        }
        tally
    }

    /// Remote hosts whose first snapshot is still in flight, in `backends`
    /// order. Such a host mirrors no rows yet, so the session table would look
    /// complete while sessions are still on their way — this is what the table's
    /// trailing "loading" line (`draw::connecting_row_label`) hangs off.
    ///
    /// Per host, and only ever per host: every backend mirrors independently, so
    /// one box still dialing says nothing about the rows of a box that has
    /// already answered. A connected host's sessions are on screen while its
    /// neighbours are still loading, and the line below them names only who is
    /// actually being waited on.
    ///
    /// See [`Backend::awaiting_sessions`] for why this is not simply
    /// `ConnState::Connecting`.
    pub(super) fn connecting_hosts(&self) -> Vec<HostId> {
        self.backends
            .iter()
            .skip(1)
            .filter(|b| b.awaiting_sessions())
            .map(|b| b.host_id())
            .collect()
    }

    /// Enabled hosts in panel order for the launch/resume pickers. The backend
    /// vector keeps its own order: index zero always owns this machine.
    pub(super) fn ordered_hosts(&self) -> Vec<HostId> {
        let mut hosts: Vec<_> = self.backends.iter().map(Backend::host_id).collect();
        if let Some(order) = &self.extra_prefs.host_order {
            hosts.sort_by_key(|host| {
                order
                    .iter()
                    .position(|h| h == &host.0)
                    .unwrap_or(usize::MAX)
            });
        }
        hosts
    }

    /// Sessions currently on `host`, split into `(running, attached)` — the
    /// counts the hosts panel shows. `attached` counts rows this dashboard holds
    /// a window for, which is the number that answers "what am I actually
    /// looking at on that box".
    pub(super) fn host_session_counts(&self, host: &HostId) -> (usize, usize) {
        let rows: Vec<&LauncherState> = self.sessions.iter().filter(|s| &s.host == host).collect();
        let attached = rows
            .iter()
            .filter(|s| self.window_id_for_session(s).is_some())
            .count();
        (rows.len(), attached)
    }

    // =============================================================================
    // Window bindings
    // =============================================================================

    /// Record the local window the dashboard just opened for a session, keyed by
    /// its binding token (a remote `pool_session` or a local `launch_id`, §6),
    /// so the dashboard can resolve and prune it. Used by both the remote attach
    /// path and the local spawn path.
    pub(super) fn record_window_binding(
        &mut self,
        host: HostId,
        token: String,
        window: WindowId,
        attach_id: &str,
    ) -> bool {
        let report = match self
            .window_bindings
            .finish_attempt(attach_id, &host, &token)
        {
            bindings::SpawnCompletion::Bind(report) => report,
            // A late terminal reply can carry an ID already reused by the new
            // view, even before that newer spawn returns. The old wrapper
            // handles its own exit; this reply cannot safely drive a pane.
            bindings::SpawnCompletion::Superseded => return false,
        };
        self.cancel_window_close(&host, &token);
        // A terminal can reuse a window ID before the event loop drains a
        // previous wrapper's reap. The new occupant owns the ID now.
        self.reap_window_queue.retain(|old| old != &window);
        self.window_bindings
            .record(host, token, window, Some(attach_id.to_string()));
        // Bindings feed `is_detached_row`, which is a *sort key*: binding a
        // window lifts the row out of the detached tier. This is the
        // `Enter`-on-a-detached-row path, so the row that just climbed the list
        // is the very one the user is acting on — and a background auto-reattach
        // must not drag the cursor off whatever they were looking at either.
        self.mark_dirty(Cursor::FollowSession);
        if let Some(report) = report {
            self.apply_detach_reports(vec![report], ReportOrigin::Live);
            return false;
        }
        true
    }

    /// Withdraw the optimistic removal if the user detached or opened a new
    /// view while the previous window's close was waiting to be sent.
    fn cancel_window_close(&mut self, host: &HostId, token: &str) {
        self.unconfirmed_window_closes
            .retain(|p| &p.host != host || p.token != token);
        if let Some(i) = self
            .pending_session_close
            .iter()
            .position(|p| &p.host == host && p.token == token)
        {
            let close = self.pending_session_close.swap_remove(i);
            if let Some(backend) = self.backend_for(host) {
                backend.unpresume_killed(&close.key);
            }
        }
    }

    pub(super) fn begin_reattach(&mut self, host: &HostId, token: &str) -> std::sync::Arc<str> {
        self.cancel_window_close(host, token);
        self.window_bindings.supersede_openings(host, token);
        self.window_bindings.supersede(&bindings::BindingKey {
            host: host.clone(),
            token: token.to_owned(),
        });
        self.mark_dirty(Cursor::FollowSession);
        self.window_bindings.begin_attempt()
    }

    /// Retire the binding for `(host, token)` — the explicit `D` detach, where
    /// the user closes the attach window but leaves the pooled session running.
    /// The row stays; it just sinks into the detached tier, so this goes through
    /// the same invalidate-and-follow dance as every other binding change rather
    /// than poking `window_bindings` directly.
    ///
    /// The pool's attached bit goes with it (`Backend::presume_detached`). It is
    /// *our* attach that set it, and the host won't know it ended until its own
    /// hook fires a round trip later — during which a detached row still calling
    /// itself attached is drawn as held by another terminal, offering a steal of
    /// the session `D` just handed back. Presuming here rather than leaving it to
    /// the reload is the same trade the kill makes: a guess the host is about to
    /// confirm, made where the user can see the answer.
    pub(super) fn retire_window_binding(&mut self, host: &HostId, token: &str) {
        self.cancel_window_close(host, token);
        self.window_bindings.supersede_openings(host, token);
        self.window_bindings.remove(host, token);
        if let Some(key) = self.pooled_session_key(host, token)
            && let Some(backend) = self.backend_for(host)
        {
            backend.presume_detached(&key);
        }
        self.mark_dirty(Cursor::FollowSession);
    }

    /// Pooled rows served by this machine's daemon can appear on the direct
    /// local backend too. Their sessions survive window closure, so they need
    /// the same snapshot backstop when the reporter goes missing.
    pub(super) fn has_pooled_windows(&self) -> bool {
        self.window_bindings.has_remote()
            || self.sessions.iter().any(|s| {
                s.pool_session
                    .as_ref()
                    .is_some_and(|token| self.window_bindings.window_for(&s.host, token).is_some())
            })
    }

    /// Drop bindings whose window is no longer among `live` (a Terminal
    /// snapshot's window ids), returning the dropped keys. Wired into the reload
    /// loop so a slept laptop / dropped ssh empties those *remote* rows cleanly
    /// (§5); for a *local* session, window death and launcher death coincide (the
    /// kitty window's SIGHUP kills the launcher), so the row already left via its
    /// state file and this just garbage-collects the stale binding (§6). A
    /// no-op until the dashboard holds a binding.
    pub(super) fn prune_detached_sessions(
        &mut self,
        live: &HashSet<WindowId>,
    ) -> Vec<bindings::BindingKey> {
        if self.window_bindings.is_empty() {
            return Vec::new();
        }
        let dropped = self.window_bindings.prune_dead(live);
        if !dropped.is_empty() {
            // The dropped rows just became detached, and detachment is a sort
            // key — without invalidating the visible cache they'd draw the
            // unplugged icon (computed live) while staying put in the old order
            // until some unrelated reload happened to bump the version. Nothing
            // reloads when an attach window closes, so "until" could be minutes.
            // The re-sort then sinks them to the detached tier, so the cursor
            // stays on the session it was on, whether or not it is one of them.
            self.mark_dirty(Cursor::FollowSession);
        }
        dropped
    }

    /// Retire the bindings named by a batch of detach reports — the attach
    /// windows that just told us their session ended (§5). Spent windows are
    /// queued for closing; see [`attach_window_is_spent`].
    ///
    /// This is the event that replaces polling for the common case. It is
    /// deliberately allowed to be *wrong in one direction only*: a report can
    /// arrive for a binding we no longer hold (the snapshot prune beat it, or the
    /// user pressed `D`), which is a no-op; it can never invent a window, because
    /// only a live attach can send one. The snapshot prune stays as the backstop
    /// for the reverse case — a report that never came because the terminal was
    /// killed outright.
    ///
    /// Returns whether anything changed, so the caller can redraw. The
    /// expected-attached memory survives (see `prune_token`), so a host coming
    /// back still restores the window.
    ///
    /// `origin` gates the one destructive thing this does — ending the session
    /// behind a window the user closed (see [`closed_by_the_user`]). A
    /// dashboard-initiated close must therefore **retire the binding before
    /// closing the window** (`D` does). A close-without-kill path that skipped
    /// the retire would read as the user's.
    ///
    /// `X` and restart don't retire, and don't need to: they close the window
    /// *because* they are ending that session, so the queued close asks for
    /// exactly what is already happening. It is not merely harmless but the
    /// better of the two orderings — since the kill now goes out optimistically
    /// (`run::start_kill`), the one case where it lands on something still alive
    /// is a host that never took the first request, and there a second attempt a
    /// second later is a free retry rather than a duplicate.
    pub(super) fn apply_detach_reports(
        &mut self,
        reports: Vec<state::DetachReport>,
        origin: ReportOrigin,
    ) -> bool {
        let mut changed = false;
        for report in reports {
            // An old wrapper only names the pooled session. Its window can
            // already have been replaced, so let the terminal snapshot prune it.
            let Some(attach_id) = report.attach_id.as_deref() else {
                continue;
            };
            if origin == ReportOrigin::Live && self.window_bindings.defer_opening_report(&report) {
                continue;
            }
            let host = HostId(report.host.clone());
            let Some(retired) = self
                .window_bindings
                .prune_token(&host, &report.token, attach_id)
            else {
                continue;
            };
            let unconfirmed = self.launches.close_attempt(&host, &report.token, attach_id);
            changed = true;
            // A window the *user* closed, seen while we were running
            // (§`ReportOrigin`): a request to end the session, unless they asked
            // otherwise. Either way the client that held the pty was ours and is
            // gone, which is the one thing the host cannot know yet.
            if origin == ReportOrigin::Live
                && closed_by_the_user(report.status)
                && let Some(key) = self.closed_session_key(&host, &report.token, unconfirmed)
            {
                match self.on_window_close {
                    config::OnWindowClose::Close => {
                        // The row goes **now**, on the strength of a close that
                        // is decided but not yet due — the same optimism
                        // `run::start_kill` applies to `X`, moved from when the
                        // request goes out to when it is settled. What the wait
                        // below guards against is a *quitting terminal*, not a
                        // user who might change their mind, so nothing about it
                        // belongs on screen. A dashboard that dies inside the
                        // wait takes the presumption with it exactly as it takes
                        // the queued close, so the two can't disagree.
                        if let Some(backend) = self.backend_for(&host) {
                            backend.presume_killed(&key);
                        }
                        self.pending_session_close.push(PendingClose {
                            host: host.clone(),
                            key,
                            token: report.token.clone(),
                            due: Instant::now() + CLOSE_ON_WINDOW_CLOSE_DELAY,
                        });
                    }
                    // The session stays, so the row does too — and it must not
                    // spend the round trip until the host's own `Delta` reading
                    // as held by another terminal, which is what the pool's
                    // still-true attached bit makes of a row with no window
                    // here. Nobody took the pty from us: a 129 is the terminal
                    // tearing our window down, never a steal.
                    config::OnWindowClose::Detach => {
                        if let Some(backend) = self.backend_for(&host) {
                            backend.presume_detached(&key);
                        }
                    }
                }
            }
            // The wrapper's own wall-clock measurement wins over the binding's
            // age, which is an `Instant` and so does not advance while the
            // machine is suspended: a laptop that slept through an eight-hour
            // attach would otherwise judge it by the minutes it was awake for.
            let held_for = report
                .held_secs
                .map_or(retired.held_for, Duration::from_secs);
            if attach_window_is_spent(held_for, report.status) {
                // The wrapper exits on a spent attach, so the window is closing
                // under its own steam and this is usually a no-op — as it is for
                // a window the user closed themselves. It still earns its place
                // for the attach that ran *unwrapped* (no resolvable reporter
                // exe, so this report came from somewhere else) and for any
                // backend that holds an exited command pane regardless: left
                // behind, the window is a corpse wearing a session's clothes —
                // `Enter` on the row opens a *second* window beside it, and on
                // zellij it sits invisible in the shared sessions tab inflating
                // every `list-panes`.
                self.reap_window_queue.push(retired.window);
            } else {
                let msg = self.refused_attach(&host, &report);
                self.set_status(msg, true);
            }
        }
        if changed {
            // Detachment is a sort key, and this path runs outside any reload.
            // A report arrives on its own schedule — the user is looking at the
            // list, not pressing anything — so a row sinking into the detached
            // tier must not take the cursor with it, nor hand it to whichever
            // row rises into the vacated index.
            self.mark_dirty(Cursor::FollowSession);
            self.write_window_bindings_file();
        }
        changed
    }

    fn closed_session_key(
        &mut self,
        host: &HostId,
        token: &str,
        unconfirmed: Option<launch::UnconfirmedLaunch>,
    ) -> Option<SessionKey> {
        let Some(launch) = unconfirmed else {
            return self.pooled_session_key(host, token);
        };
        let now = Instant::now();
        let remote = launch.connected_owner(self.backend_for(host), now)?;
        let published = remote.confirmed_open(token);
        if self.on_window_close == config::OnWindowClose::Detach {
            return published.map(|p| p.key);
        }
        if published.is_some() || !remote.tower_enabled() {
            // The issuing miao-server never reuses a reservation name in one
            // daemon lifetime. Tower can resume a different worker under the
            // same ID, so an unseen Tower row cannot satisfy a delayed close.
            self.unconfirmed_window_closes.push(UnconfirmedWindowClose {
                host: host.clone(),
                token: token.to_owned(),
                launch,
                published,
                due: now + CLOSE_ON_WINDOW_CLOSE_DELAY,
            });
        }
        None
    }

    /// Take the queued closes whose [`CLOSE_ON_WINDOW_CLOSE_DELAY`] has elapsed
    /// by `now`, leaving the rest queued. `now` is passed rather than read so
    /// the wait is testable without one.
    pub(super) fn take_due_session_closes(
        &mut self,
        now: Instant,
    ) -> Vec<(HostId, state::SessionKey)> {
        let mut due = Vec::new();
        self.unconfirmed_window_closes.retain(|p| {
            let backend = self.backends.iter().find(|b| b.host_id() == p.host);
            let Some(remote) = p.launch.connected_owner(backend, now) else {
                return false;
            };
            let published = remote.confirmed_open(&p.token);
            if p.published.is_some() && published != p.published {
                return false;
            }
            if now >= p.due
                && let Some(worker) = published
            {
                due.push((p.host.clone(), worker.key));
                return false;
            }
            true
        });
        self.pending_session_close.retain(|p| {
            if p.due <= now {
                due.push((p.host.clone(), p.key.clone()));
                false
            } else {
                true
            }
        });
        due
    }

    /// When the earliest queued close comes due, so the run loop's input wait
    /// doesn't sleep past it (the same clamp `settle_reload_at` gets). Without
    /// it an idle dashboard would fire the kill up to one `event_poll_ms` late.
    pub(super) fn next_session_close_due(&self) -> Option<Instant> {
        let now = Instant::now();
        self.pending_session_close
            .iter()
            .map(|p| p.due)
            .chain(
                self.unconfirmed_window_closes
                    .iter()
                    .map(|p| if p.due > now { p.due } else { p.launch.expires }),
            )
            .min()
    }

    // =============================================================================
    // Detached and pooled rows
    // =============================================================================

    /// What to say about an attach that came back refused, and — for the two
    /// refusals captain-miao mints itself — the correction it is worth applying
    /// to the row it was about.
    ///
    /// An attach is the only operation that actually takes the pty's lock, so
    /// its answer is a transaction's, not an observation's: authoritative for
    /// the instant it happened, in a way no query about the same session can
    /// be. `ATTACH_EXIT_BUSY` therefore settles the attached bit and
    /// `ATTACH_EXIT_STALE` settles the row's existence, and both are spent here
    /// rather than left in a window the user is not looking at. The host says
    /// the same thing a round trip later — a refusal fires the pool's `on_busy`
    /// hook, a dead session its `Removed` — which is what ends the presumption.
    ///
    /// Every other status keeps the old text. The reason for those (ssh auth, a
    /// missing server, a shell that died on the way) exists only as the output
    /// held in that window, so pointing at it is the whole of what we know.
    fn refused_attach(&self, host: &HostId, report: &state::DetachReport) -> String {
        // The correction, where there is still a row and a backend to apply it
        // to. A refusal for a row that has since gone needs none — the message
        // is still worth saying, since it explains a window the user watched
        // open and close.
        let correct = |apply: fn(&Backend, &SessionKey)| {
            if let (Some(key), Some(backend)) = (
                self.pooled_session_key(host, &report.token),
                self.backend_for(host),
            ) {
                apply(backend, &key);
            }
        };
        match report.status {
            Some(state::ATTACH_EXIT_BUSY) => {
                correct(Backend::presume_attached);
                // Name the steal by its live binding, so a remap shows through.
                match self.keymap.primary_key(keymap::Command::StealAttach) {
                    Some(steal) => format!(
                        "{} is attached in another terminal — {steal} steals it",
                        report.token
                    ),
                    None => format!("{} is attached in another terminal", report.token),
                }
            }
            Some(state::ATTACH_EXIT_STALE) => {
                // Not a live session any more, so the row is the stale thing —
                // the same presumption `X` makes, reached by evidence rather
                // than by intent.
                correct(Backend::presume_killed);
                format!("{} is no longer a live session", report.token)
            }
            _ => format!("Attach to {} failed — see its window", report.token),
        }
    }

    /// The `SessionKey` of the pooled session `token` names on `host`, for the
    /// host to re-resolve to a pid at signal time (§the key is opaque here).
    /// `None` once the row is gone — a session that already ended needs no
    /// ending, which is what makes a report arriving after `X` or a restart a
    /// no-op rather than a signal at a recycled pid.
    fn pooled_session_key(&self, host: &HostId, token: &str) -> Option<state::SessionKey> {
        self.sessions
            .iter()
            .find(|s| &s.host == host && s.pool_session.as_deref() == Some(token))
            .map(|s| s.key())
    }

    // =============================================================================
    // Transitions a reload notices
    // =============================================================================

    /// Window ids whose launch just transitioned into `FailedToStart` since the
    /// previous reload — the held error windows the dashboard should focus once.
    /// Restricted to local sessions that resolve to a window (via the binding
    /// the spawn recorded, or the self-reported `window_id` for a hand-launched
    /// one): a remote/headless launch failure has no local window to bring
    /// forward. A row whose previous status was already `FailedToStart` is
    /// excluded so the focus fires once, not every reload.
    pub(super) fn newly_failed_windows(
        &self,
        prev_status: &HashMap<FlagKey, SessionStatus>,
        sessions: &[LauncherState],
    ) -> Vec<WindowId> {
        sessions
            .iter()
            .filter(|s| {
                s.status == SessionStatus::FailedToStart
                    && prev_status.get(&flag_key(s)) != Some(&SessionStatus::FailedToStart)
                    && s.host.is_local()
            })
            .filter_map(|s| self.window_id_for_session(s))
            .collect()
    }

    /// Windows to close for rows that departed since the previous reload — a
    /// launcher whose state file vanished without a clean kill (crash, SIGKILL, or
    /// the file removed), or a remote pool session the host reported gone. Each
    /// such session spawned `hold: true`, so zellij holds its exited command pane
    /// open: buried in the shared `miao:sessions` tab, invisible (only the z-order
    /// top shows), unreachable except via zellij's floating-cycle keybinds, and
    /// counted in every `list-panes` (~20ms/pane). Resolve the window the dashboard
    /// bound to the departed row (through the still-lingering binding — a local
    /// `launch_id` binding has no other collector, `prune_dead` being remote-only),
    /// drop that stale binding, and return the window for the run loop to
    /// `close_window` best-effort.
    ///
    /// Gated to `floating_sessions` backends (D2): zellij is where a departed
    /// session's pane can linger *invisibly*. Elsewhere the window is a visible
    /// tab whose occupant now decides its own fate — sessions spawn `hold:
    /// false`, so a launcher or attach that returns takes the window with it,
    /// and one still on screen is one still running or deliberately held. A
    /// departed *remote* row is only
    /// reaped when its host is still `Connected` — a disconnect clears the mirror
    /// (every row departs) yet the pool session and its local attach window live
    /// on, and reconnect brings the row back, so tearing that attach window down
    /// would be wrong. `FailedToStart` rows never reach here: their launcher is
    /// alive holding the error, so the row hasn't departed.
    pub(super) fn reap_departed_windows(
        &mut self,
        prev_sessions: &[LauncherState],
    ) -> Vec<WindowId> {
        if !self.capabilities.floating_sessions {
            return Vec::new();
        }
        let alive: HashSet<FlagKey> = self.sessions.iter().map(flag_key).collect();
        let mut reaped = Vec::new();
        for s in prev_sessions {
            if alive.contains(&flag_key(s)) {
                continue;
            }
            // A foreign-terminal row's window lives in another terminal instance;
            // closing its overlapping id through this backend would mis-target an
            // unrelated window. (Its binding isn't in `window_bindings` anyway —
            // it's carried in `foreign_bindings` — so `remove` would no-op, but be
            // explicit.)
            if self.foreign_terminal(s).is_some() {
                continue;
            }
            // Tower keeps its workers through a miao-server upgrade. Its own
            // subscription can also reconnect while miao-server stays online.
            let backend = self.backend_for(&s.host);
            // Switching to Tower stops observing the legacy pool. Its running
            // sessions and attachment windows still belong to their users.
            if backend.is_some_and(Backend::is_ssh_tower) && !crate::backend::is_tower_key(&s.key())
            {
                continue;
            }
            if crate::backend::is_tower_key(&s.key())
                && (self.upgrading.contains(&s.host)
                    || matches!(backend, Some(Backend::Remote(remote)) if !remote.tower_reported()))
            {
                continue;
            }
            // A departed row on a host that is merely *unreachable* is not
            // evidence the session died: a disconnect clears the mirror (every
            // row departs) while the pooled session and its local attach window
            // live on, and reconnect brings the row back. A host that's gone
            // from the configuration entirely can't bring anything back, so its
            // orphaned window is reaped.
            if backend.is_some_and(|b| !b.conn_state().is_connected()) {
                continue;
            }
            // Only windows the dashboard itself created are reaped, and the
            // binding (a local `--launch-id` spawn or a pool attach) is that
            // proof: removing it yields the window and retires the stale entry
            // in one step (a local `launch_id` binding has no other collector —
            // `prune_dead` runs only for attachments). A token-less
            // hand-launched row resolves only through its self-reported window
            // id, which names the user's own pane, not dashboard terrain —
            // never closed.
            if let Some(token) = s.binding_token().map(str::to_string)
                && let Some(wid) = self.window_bindings.remove(&s.host, &token)
            {
                reaped.push(wid);
            }
        }
        reaped
    }

    // =============================================================================
    // The window-bindings file
    // =============================================================================

    /// Seed the in-memory `WindowBindings` from `window-bindings.json` at startup
    /// so a dashboard that restarts while sessions keep running can still resolve
    /// their windows (§6). A stale entry (its window died while
    /// the dashboard was off) is cleared by the first reload's `prune_dead`,
    /// which diffs against the live terminal snapshot. Idempotent; called once
    /// before the first reload.
    ///
    /// Probe only real local launcher PIDs. For remote processes and Tower's
    /// synthetic session keys, the terminal snapshot tells us whether the
    /// attach window survived the dashboard restart.
    pub(super) fn seed_window_bindings_from_disk(&mut self) {
        let entries: Vec<state::WindowBinding> =
            state::read_json(&state::window_bindings_path()).unwrap_or_default();
        self.seed_window_bindings(entries);
    }

    /// Seed the in-memory bindings from previously-persisted entries (split from
    /// the disk read so the liveness / reap logic is unit-testable).
    ///
    /// A binding from **another terminal instance** (its `terminal` differs from
    /// this dashboard's identity) is inert here — its window id names an
    /// overlapping foreign namespace, so it must never be validated or reaped
    /// through this backend. A live one is stashed in `foreign_bindings` to be
    /// carried through every rewrite verbatim (switch back to that terminal and it
    /// resolves again); a dead-local-pid one resolves nothing anywhere, so it's
    /// dropped entirely.
    ///
    /// For a **same-terminal** binding: a dead-local-pid entry is a leaked held
    /// pane from a previous dashboard's crashed launcher — on a floating-sessions
    /// backend it's queued for the run loop to close (same reason as
    /// [`App::reap_departed_windows`]); on kitty it's just dropped (the held
    /// window stays as forensics).
    pub(super) fn seed_window_bindings(&mut self, entries: Vec<state::WindowBinding>) {
        *self.last_bindings.borrow_mut() = Some(entries.clone());
        for b in entries {
            let host = HostId(b.host.clone());
            let alive = !host.is_local()
                || crate::backend::is_tower_key(&SessionKey::from_launcher_pid(b.launcher_pid))
                || state::is_process_alive(b.launcher_pid);
            if b.terminal != self.terminal_identity {
                // Foreign terminal: preserve a live one for persistence; drop a
                // dead-local-pid one (it resolves nothing in any terminal). Never
                // reaped — closing another terminal's pane id here mis-targets.
                if alive {
                    self.foreign_bindings.push(b);
                }
                continue;
            }
            if alive {
                self.window_bindings
                    .record(host, b.token, b.window_id, b.attach_id);
            } else if self.capabilities.floating_sessions {
                self.reap_window_queue.push(b.window_id);
            }
        }
    }

    /// Rewrite `window-bindings.json` from the live rows + the in-memory bindings
    /// (§6): for each session that resolves to a window, emit
    /// `{ window_id, host, launcher_pid, token, attach_id, terminal }`. The dashboard is the
    /// sole writer; the external `focus --window-id` bell keybind and the next
    /// startup seed read it back. Called each reload.
    ///
    /// The emitted set is the union of (a) the same-terminal bindings the current
    /// session list still resolves — each stamped with this dashboard's own
    /// identity — and (b) every *foreign*-terminal binding seeded from disk,
    /// carried through verbatim. A foreign binding's window lives in another
    /// terminal instance (Kitty window ids and zellij pane ids overlap), so it
    /// can't be validated against this backend's snapshot; dropping it would lose
    /// the window a session shows in that other terminal (switch back and it
    /// resolves again — the whole point of the isolation).
    pub(super) fn write_window_bindings_file(&self) {
        let mut entries: Vec<state::WindowBinding> = self
            .sessions
            .iter()
            .filter_map(|s| {
                // `window_id_for_session` already returns `None` for a foreign
                // local row, so only same-terminal (and remote-attach) rows reach
                // here — stamp each with this dashboard's own identity.
                let window_id = self.window_id_for_session(s)?;
                // The token the row carries home. A token-less (hand-launched)
                // session has none; key the bell projection on its self-reported
                // window with an empty token (the bell only needs window → pid).
                let token = s.binding_token().unwrap_or_default().to_string();
                Some(state::WindowBinding {
                    window_id,
                    host: s.host.0.clone(),
                    launcher_pid: s.launcher_pid,
                    attach_id: self
                        .window_bindings
                        .attach_id_for(&s.host, &token)
                        .map(str::to_owned),
                    token,
                    terminal: self.terminal_identity.clone(),
                })
            })
            .collect();
        // A switch to Tower leaves legacy sessions running without a legacy
        // subscription. Keep their bindings while the original windows live,
        // so switching back (even after a dashboard restart) finds them.
        if let Some(previous) = self.last_bindings.borrow().as_ref() {
            entries.extend(
                previous
                    .iter()
                    .filter(|b| {
                        let host = HostId(b.host.clone());
                        b.terminal == self.terminal_identity
                            && self.backend_for(&host).is_some_and(Backend::is_ssh_tower)
                            && !crate::backend::is_tower_key(&SessionKey::from_launcher_pid(
                                b.launcher_pid,
                            ))
                            && self.window_bindings.window_for(&host, &b.token)
                                == Some(&b.window_id)
                    })
                    .cloned(),
            );
        }
        entries.extend(self.foreign_bindings.iter().cloned());
        if self.last_bindings.borrow().as_ref() == Some(&entries) {
            return;
        }
        self.persist_json(state::window_bindings_path(), entries.clone());
        *self.last_bindings.borrow_mut() = Some(entries);
    }

    // =============================================================================
    // Selection bounds, and the status line
    // =============================================================================

    pub(super) fn clamp_selection(&mut self) {
        let len = self.visible_len();
        if len == 0 {
            self.table_state.select(None);
        } else {
            let i = self
                .table_state
                .selected()
                .map(|i| i.min(len - 1))
                .unwrap_or(0);
            self.table_state.select(Some(i));
        }
    }

    pub(super) fn reset_selection(&mut self) {
        self.launches.clear_selection();
        let len = self.visible_len();
        self.table_state
            .select(if len == 0 { None } else { Some(0) });
    }

    /// Show a shared notification and retain it in the message log.
    pub(super) fn set_status(&mut self, msg: String, is_error: bool) {
        let level = if is_error {
            notifications::Level::Error
        } else {
            notifications::Level::Info
        };
        self.notify(level, msg);
    }

    /// Open the message-log popup, parked on the newest entry.
    pub(super) fn open_message_log(&mut self) {
        self.message_view = Some(messages::MessageLogView::at_bottom());
        self.input_mode = InputMode::Messages;
    }

    pub(super) fn close_message_log(&mut self) {
        self.message_view = None;
        self.input_mode = InputMode::Normal;
    }

    /// Borrow the selected session without cloning. Preferred for read-only
    /// access (status checks, field reads) — especially on the per-tick paths —
    /// since the reference points into `self.sessions`, not the temporary
    /// `visible_sessions` Vec, so it outlives that Vec.
    pub(super) fn selected_session_ref(&self) -> Option<&LauncherState> {
        if self.launches.selected().is_some() {
            return None;
        }
        let i = self.table_state.selected()?;
        self.nth_visible(i)
    }

    pub(super) fn selected_session(&self) -> Option<LauncherState> {
        self.selected_session_ref().cloned()
    }

    pub(super) fn selected_window_id(&self) -> Option<WindowId> {
        self.selected_session_ref()
            .and_then(|s| self.window_id_for_session(s))
    }

    // =============================================================================
    // Resolving a session to its window
    // =============================================================================

    /// The *local* window showing this session — the single choke point every
    /// `s.window_id` consumer routes through (§6). The dashboard
    /// owns the binding for any session it spawned: it resolves the session's
    /// **token** (a local session's `launch_id`, a remote one's `pool_session`)
    /// to the window it opened. A token-less local session — hand-launched
    /// `miao launch claude`, or a launcher predating `launch_id` — self-reported
    /// `window_id`, so fall back to that. Returns `None` for a remote session we
    /// aren't attached to (no local window); preview / focus / move-to-tab then
    /// no-op rather than target a phantom.
    pub(super) fn window_id_for_session(&self, s: &LauncherState) -> Option<WindowId> {
        // A local row whose stamped terminal differs from the dashboard's own
        // lives in a different terminal instance — Kitty window ids and zellij
        // pane ids overlap, so no window op here can safely target it. Return
        // `None` so preview / focus / move-to-tab no-op rather than drive a
        // foreign namespace's id. A terminal-less row (headless launch) keeps
        // today's behavior. The in-memory binding map holds only same-terminal
        // bindings (foreign ones are carried in `foreign_bindings` for
        // persistence, never resolved), so the lookup below can't reach a foreign
        // window either.
        if self.foreign_terminal(s).is_some() {
            return None;
        }
        if let Some(t) = s.binding_token() {
            return self.window_bindings.window_for(&s.host, t).cloned();
        }
        // Token-less: only a local session can self-report a window to fall back
        // to; a remote session has no such path.
        s.host.is_local().then(|| s.window_id.clone()).flatten()
    }

    /// The pid of the process this dashboard's window is actually running, when
    /// that is a pid *this* machine can see — so a teardown can let it exit
    /// before closing the window out from under it (`close_window_when_free`).
    ///
    /// Only an **unpooled** session qualifies: such a session *is* its window,
    /// so the window runs the launcher and `launcher_pid` names it. A pooled
    /// session's window runs an attach client instead, and its `launcher_pid`
    /// belongs to the pool's process namespace — which on this machine is this
    /// same process table, so the number would resolve to a live local process
    /// that has nothing to do with the window.
    ///
    /// Two conditions, because either alone is a way to get a foreign pid. The
    /// **host** must be unpooled, or the pid is a remote launcher's and belongs
    /// to another machine's table entirely. And the **row** must be unpooled
    /// too: a direct-local dashboard is an unpooled host that still lists the
    /// pooled sessions its own daemon holds for a remote client, and each of
    /// those carries a launcher pid this table can answer for and must not be
    /// asked about.
    ///
    /// `None` therefore means "no pid to wait on", not "nothing is running": the
    /// caller closes the window the old way, which is all it ever did.
    ///
    /// A backend must say so *positively*: a row whose host has since left the
    /// config resolves to no backend at all, and reading that as "not pooled"
    /// would hand back the very thing the gate exists to refuse.
    pub(super) fn window_process_pid(&self, s: &LauncherState) -> Option<u32> {
        (self
            .backend_for(&s.host)
            .is_some_and(|b| !b.capabilities().pooled)
            && s.pool_session.is_none())
        .then_some(s.launcher_pid)
    }

    /// The terminal instance a *local* session lives in when it differs from the
    /// dashboard's own — `Some(identity)` marks a foreign, window-inert row (D6);
    /// `None` for a same-terminal, terminal-less, or remote session. Local rows
    /// only: a remote session's window is its local ssh-attach window (in *this*
    /// terminal), so the remote launcher's `terminal` field is irrelevant here.
    pub(super) fn foreign_terminal(&self, s: &LauncherState) -> Option<String> {
        if !s.host.is_local() {
            return None;
        }
        let term = s.terminal.as_ref()?;
        (Some(term) != self.terminal_identity.as_ref()).then(|| term.clone())
    }

    // =============================================================================
    // Focus, attach, and what a row can do
    // =============================================================================

    /// Decide how to act on a live session: focus its local window (a local
    /// session, or an already-attached remote), attach a new window to a running
    /// remote we aren't attached to, or — for a remote with no pool name yet —
    /// report it isn't attachable (setting a status). Shared by `Enter` on a
    /// dashboard row and the browser.
    pub(super) fn focus_or_attach(&mut self, s: &LauncherState) -> Option<Action> {
        // A foreign-terminal row has no window this backend can drive; say so
        // rather than silently no-op (kill still works — it signals by pid).
        if let Some(identity) = self.foreign_terminal(s) {
            self.set_status(
                format!("Session lives in {identity}; window actions unavailable here"),
                true,
            );
            return None;
        }
        if let Some(wid) = self.window_id_for_session(s) {
            return Some(Action::FocusWindow(wid));
        }
        // A detached pooled session: attach-then-focus *immediately*, so the
        // user watches the ssh progress in the window rather than staring at a
        // frozen dashboard (§9 — today's behavior, now the explicit contract).
        // A row with no pool session can't be here: `collect_sessions` filters
        // those out entirely (see `is_actionable_row`).
        // A local, unpooled session with no window yields `None` — nothing to
        // focus and nothing to attach to.
        let pool = s.pool_session.as_ref()?;
        // …unless another client holds the pty, in which case attaching is a
        // *steal* and has to be asked rather than done. Left to the attach
        // wrapper, this was a window that opened, printed libshpool's refusal,
        // and closed — the answer arriving in the one place the user isn't
        // looking. Asking here also makes `Enter` agree with what the row
        // already says: the confirm appears on exactly the rows drawn with the
        // held-elsewhere glyph, since both key on the same bit. An *unknown*
        // bit attaches as before and lets the wrapper refuse if it must —
        // guessing "held" from a pool we couldn't read would put a confirm in
        // front of every row.
        if s.attached == Some(true) {
            self.confirm_action(
                "Another terminal is attached — kick it?".to_string(),
                "attach",
                Action::AttachRemoteRunning {
                    host: s.host.clone(),
                    pool_session: pool.clone(),
                    force: true,
                },
            );
            return None;
        }
        Some(Action::AttachRemoteRunning {
            host: s.host.clone(),
            pool_session: pool.clone(),
            force: false,
        })
    }

    /// Whether a row is one this dashboard can act on, and therefore worth a
    /// slot in the list (§9).
    ///
    /// The case this excludes: a session on a remote host that isn't in that
    /// host's pty pool — one the *server's own* dashboard spawned into a zellij
    /// pane. The daemon's snapshot is every state file, pooled or not, so such
    /// rows do arrive; but there is no pool session to attach to, so `Enter`
    /// dead-ends. The review challenged hiding them (an attention state on a
    /// hidden row goes invisible remotely) and reaffirmed it: **the dashboard is
    /// for actionable sessions** — a row this dashboard can neither attach nor
    /// act on doesn't earn a slot, the hosts panel's session count keeps them
    /// countable, and the host's own dashboard remains their surface.
    ///
    /// (If this ever needs softening, the recorded refinement is: hide *unless*
    /// the row has an attention state.)
    fn is_actionable_row(&self, s: &LauncherState) -> bool {
        // Sessions on this machine are always actionable: an unpooled one *is*
        // its window, and a pooled one is reachable through the local pool.
        if s.host == self.backends[0].host_id() {
            return true;
        }
        s.pool_session.is_some()
    }

    /// A pooled session on another host that this dashboard currently holds no
    /// window for. It sorts into its own tier at the bottom of the list and
    /// carries its own icon, so "still running over there, just not on my
    /// screen" reads differently from "idle in front of me" (§9).
    pub(super) fn is_detached_row(&self, s: &LauncherState) -> bool {
        s.pool_session.is_some() && self.window_id_for_session(s).is_none()
    }

    /// Whether the pool-only keys (`D`, the steal, `Space A`) can apply to
    /// anything — which is what decides whether the help list mentions them at
    /// all (an unsupported affordance is hidden, never offered as a key that
    /// only errors).
    ///
    /// Two ways to be true, and the second is why this isn't just a capability
    /// read. A host that pools its sessions makes them apply to every row it
    /// serves, present or not. But a *direct-local* dashboard pools nothing and
    /// can still be looking at pooled rows: the daemon on this machine holds
    /// sessions launched by a remote client, and they arrive through the same
    /// `sessions/` dir this backend reads. So the rows themselves get a say.
    pub(super) fn pooling_in_play(&self) -> bool {
        self.backends.iter().any(|b| b.capabilities().pooled)
            || self.sessions.iter().any(|s| s.pool_session.is_some())
    }

    /// Which kind of detached a row is: free to take, or already held by another
    /// client. `None` for a row with a window here.
    ///
    /// Presentation only — the *tier* stays one tier (a row is out of sight
    /// either way, and the sort has no business flapping on another client's
    /// comings and goings). The split matters because `Enter` doesn't behave the
    /// same: a free row attaches, a held one needs the steal.
    ///
    /// `attached` is the host's overlay of libshpool's live bit, so `None` there
    /// means *unknown* (the pool couldn't be read) and must not read as "someone
    /// has it" — an unreadable pool would otherwise put every row behind an
    /// implied steal. Unknown falls back to `Free`, matching how the steal
    /// confirm treats it: offer the ordinary action, let the attach itself
    /// refuse if it must.
    pub(super) fn detached_kind(&self, s: &LauncherState) -> Option<format::Detached> {
        if !self.is_detached_row(s) {
            return None;
        }
        Some(if s.attached == Some(true) {
            format::Detached::HeldElsewhere
        } else {
            format::Detached::Free
        })
    }

    /// Every detached pooled session that is free to take, as the
    /// `(host, pool_session)` pairs an attach needs. The manual half of the
    /// reconnect sweep's work list, and deliberately built from the same
    /// `detached_kind` the rows are drawn from: what the list attaches is
    /// exactly what the table marks as detached-and-free.
    ///
    /// Filtered on the whole session set rather than the visible one — a search
    /// filter narrows what you're *looking at*, not what "all" means (`Space E`
    /// restart-all reads the same way).
    pub(super) fn attach_all_targets(&self) -> Vec<(HostId, String)> {
        self.sessions
            .iter()
            .filter(|s| self.detached_kind(s) == Some(format::Detached::Free))
            .filter_map(|s| Some((s.host.clone(), s.pool_session.clone()?)))
            .collect()
    }

    // =============================================================================
    // Host upgrades
    // =============================================================================

    /// The sessions stopped by `miao-server daemon stop --force`.
    fn server_pool_sessions<'a>(
        &'a self,
        host: &'a HostId,
    ) -> impl Iterator<Item = &'a LauncherState> {
        self.sessions.iter().filter(move |s| {
            &s.host == host && s.pool_session.is_some() && !crate::backend::is_tower_key(&s.key())
        })
    }

    /// Why this host's server cannot be upgraded right now, phrased for the
    /// panel — `None` when it can.
    ///
    /// Two refusals, and they are the same rule seen from two sides: an upgrade
    /// ends every session in the server's pool and brings each one back as a window
    /// *here*. A session that isn't resting would lose work to that, and a
    /// session another terminal is attached to would be taken from whoever is
    /// using it rather than restored to them.
    ///
    /// Eligibility is [`LauncherState::is_restartable`]. Explicit session
    /// restarts can interrupt work; server upgrades still require rest.
    pub(super) fn upgrade_blocker(&self, host: &HostId) -> Option<String> {
        let busy = self
            .server_pool_sessions(host)
            .filter(|s| !s.is_restartable())
            .count();
        if busy > 0 {
            return Some(format!("{busy} {} not idle", plural_sessions(busy)));
        }
        let held = self
            .server_pool_sessions(host)
            .filter(|s| self.detached_kind(s) == Some(format::Detached::HeldElsewhere))
            .count();
        if held > 0 {
            return Some(format!(
                "{held} {} attached in another terminal",
                plural_sessions(held)
            ));
        }
        None
    }

    /// Everything an upgrade of `host` will kill, in the form that brings it
    /// back. Snapshotted **before** the host is suspended — taking the backend
    /// down clears its mirror, and these rows are the only record of what was
    /// there.
    ///
    /// A session with no `session_id` yet is dropped rather than restored: there
    /// is nothing to resume it *to*. The gate already refuses such a host (a
    /// session that young is `Starting`, which is not idle), so this is a belt.
    pub(super) fn upgrade_restore_list(&self, host: &HostId) -> Vec<RestoreSpec> {
        self.server_pool_sessions(host)
            .filter_map(|s| {
                Some(RestoreSpec {
                    agent: s.agent,
                    cwd: s.cwd.clone(),
                    session_id: s.session_id.clone()?,
                })
            })
            .collect()
    }

    /// The upgrade offer for the row the hosts panel is sitting on, if any —
    /// what decides whether `u` is advertised, and the one place the panel's
    /// cursor is turned into a host.
    pub(super) fn selected_host_upgrade(&self) -> Option<crate::backend::UpgradeOffer> {
        let state = self.host_edit.as_ref()?;
        let host = state.rows.get(state.cursor)?.host();
        self.backend_for(&host)
            .and_then(crate::backend::Backend::upgrade_offer)
    }

    /// Hosts whose post-upgrade restore can run now: they owe sessions, they are
    /// connected again, **and** they have said what they are running.
    ///
    /// Connected alone is not enough, and the gap is not a subtle one:
    /// `ConnState::Connected` is stored the moment the socket answers, a full
    /// round trip before the handshake and subscribe that fetch the sessions
    /// (`awaiting_sessions` is that window, spelled once). A restore fired in
    /// there judges the host by an empty mirror it has not filled yet, so it
    /// resumes blind — and if anything the restart was supposed to end is still
    /// running, the snapshot that lands a beat later carries it alongside the
    /// duplicate we just launched.
    pub(super) fn hosts_ready_to_restore(&self) -> Vec<HostId> {
        self.upgrade_restores
            .keys()
            .filter(|h| {
                self.backends.iter().any(|b| {
                    &&b.host_id() == h && b.conn_state().is_connected() && !b.awaiting_sessions()
                })
            })
            .cloned()
            .collect()
    }

    /// Claim `host`'s restore list, dropping every spec the host is *already*
    /// reporting, and say how many that was.
    ///
    /// The drop is the invariant, not an optimisation. A resume points a second
    /// launcher at a transcript by `session_id`, so a spec whose session the
    /// host still lists would fork that session into two live agents writing the
    /// same history — the exact duplicate the failure branch of
    /// `finish_host_upgrade` refuses to risk, arrived at from the other side.
    /// The upgrade is supposed to make this unreachable (`daemon stop` does not
    /// return until the pool is actually gone), so a non-zero count means the
    /// stop did not take and is worth saying out loud rather than papering over.
    ///
    /// Only ever called for a host `hosts_ready_to_restore` cleared, so the rows
    /// consulted are a real account of the host and not a mirror still in
    /// flight.
    pub(super) fn take_upgrade_restores(&mut self, host: &HostId) -> (Vec<RestoreSpec>, usize) {
        let specs = self.upgrade_restores.remove(host).unwrap_or_default();
        let live: HashSet<&str> = self
            .sessions
            .iter()
            .filter(|s| &s.host == host)
            .filter_map(|s| s.session_id.as_deref())
            .collect();
        let before = specs.len();
        let specs: Vec<RestoreSpec> = specs
            .into_iter()
            .filter(|spec| !live.contains(spec.session_id.as_str()))
            .collect();
        let survived = before - specs.len();
        (specs, survived)
    }

    /// Take `host` off the air for the duration of its upgrade: no backend, no
    /// connection task, no redial into the window where the daemon is stopped
    /// but the new binary is not yet published.
    pub(super) fn suspend_for_upgrade(&mut self, host: &HostId) {
        self.upgrading.insert(host.clone());
        self.reconcile_backends();
    }

    /// Put `host` back on the air, whichever way its upgrade went. The fresh
    /// dial re-probes: on success it finds our digest at the cache path and no
    /// daemon, so it resolves to `UseCache` and starts one.
    pub(super) fn resume_after_upgrade(&mut self, host: &HostId) {
        self.upgrading.remove(host);
        self.reconcile_backends();
    }

    /// `Space A`: attach a window to every free detached session at once.
    ///
    /// Held-elsewhere rows are skipped rather than stolen — a steal takes
    /// someone else's terminal away, which stays a per-session decision behind
    /// its own confirm (§10.2). Saying how many were skipped keeps that from
    /// reading as a silent partial job.
    ///
    /// No confirm of its own: this only opens windows for sessions already
    /// running, `D` puts any of them back, and it is the same thing the
    /// reconnect sweep does unprompted.
    pub(super) fn request_attach_all(&mut self) -> Option<Action> {
        let targets = self.attach_all_targets();
        if targets.is_empty() {
            let held = self
                .sessions
                .iter()
                .filter(|s| self.detached_kind(s) == Some(format::Detached::HeldElsewhere))
                .count();
            let msg = match (held, self.keymap.primary_key(keymap::Command::StealAttach)) {
                (0, _) => "Nothing to attach — every session already has a window here".to_string(),
                (n, Some(key)) => format!(
                    "{n} detached {} attached in another terminal — {key} steals one",
                    plural_sessions(n),
                ),
                (n, None) => format!(
                    "{n} detached {} attached in another terminal",
                    plural_sessions(n),
                ),
            };
            self.set_status(msg, false);
            return None;
        }
        Some(Action::AttachAll { targets })
    }

    // =============================================================================
    // Preview placeholders, and the reconnect sweep
    // =============================================================================

    /// What the preview panel says when it has no captured text.
    ///
    /// The preview is a `capture_text` of the row's **local** window, so a row
    /// without one has nothing to show — ever, not "yet". Saying `(loading…)`
    /// there is a lie that never resolves, and the old fallback for a
    /// window-less row said `(no session selected)`, which is wrong in the one
    /// case it fires most: a detached pooled session, where a row very much *is*
    /// selected. Each window-less case names its own reason instead, so the
    /// panel explains the emptiness rather than implying a stuck fetch.
    pub(super) fn preview_placeholder(&self) -> String {
        let Some(s) = self.selected_session_ref() else {
            return "(no session selected)".to_string();
        };
        if let Some(identity) = self.foreign_terminal(s) {
            return format!("(session lives in {identity} — no preview here)");
        }
        match self.detached_kind(s) {
            Some(format::Detached::Free) => {
                return "(detached — attach with Enter to preview)".to_string();
            }
            Some(format::Detached::HeldElsewhere) => {
                // Name the steal by its live binding, so a remap shows through.
                return match self.keymap.primary_key(keymap::Command::StealAttach) {
                    Some(key) => format!("(attached in another terminal — {key} to steal it)"),
                    None => "(attached in another terminal)".to_string(),
                };
            }
            None => {}
        }
        if self.window_id_for_session(s).is_none() {
            return "(no window to preview)".to_string();
        }
        // Last, so the more specific reasons above still win: the row *has* a
        // live local window, this backend simply cannot read one.
        if !self.capabilities.capture {
            return "(this terminal exposes no way to read a window — no preview)".to_string();
        }
        "(loading…)".to_string()
    }

    /// Queue an attach window for every session on a just-reconnected host that
    /// the dashboard expects to be attached to but isn't (§7).
    ///
    /// Fires on the `Disconnected → Connected` edge only, tracked by each
    /// backend's reconnect epoch, so a laptop-sleep or broken-pipe reconnect
    /// restores the whole working set in one go — while a session the user
    /// deliberately detached with `D` stays detached (the `D` cleared its
    /// expectation).
    pub(super) fn sweep_reconnected_hosts(&mut self) {
        let epochs: Vec<(HostId, u64)> = self
            .backends
            .iter()
            .filter_map(|b| match b {
                Backend::Remote(r) => Some((b.host_id(), r.reconnect_epoch())),
                Backend::Local(_) => None,
            })
            .collect();
        for (host, epoch) in epochs {
            let previous = self.reconnect_epochs.insert(host.clone(), epoch);
            if previous.is_some_and(|old| epoch > old)
                && self.backend_for(&host).is_some_and(Backend::is_ssh_tower)
            {
                // The replacement daemon may now offer shared launch history.
                self.invalidate_recent_dirs(&host);
                if matches!(self.picker.as_ref().map(|p| &p.kind), Some(PickerKind::Workdir {host: current, ..}) if current == &host)
                {
                    self.sync_workdir_picker_list();
                }
            }
            let targets = self.reattach_targets(&host, previous, epoch);
            self.pending_reattach
                .extend(targets.into_iter().map(|t| (host.clone(), t)));
        }
    }

    /// The reattach work list for one host: empty unless its reconnect epoch
    /// actually advanced, then every session the dashboard expects to be
    /// attached to, holds no window for, and the host still reports as running.
    ///
    /// Split out from [`App::sweep_reconnected_hosts`] so the edge condition is
    /// unit-testable without a live connection task — `previous == None` is the
    /// host's *first* sighting (the initial connect, whose recovery is the
    /// binding re-seed's job), not a reconnect.
    pub(super) fn reattach_targets(
        &self,
        host: &HostId,
        previous: Option<u64>,
        epoch: u64,
    ) -> Vec<String> {
        if previous.is_none_or(|p| p == epoch) {
            return Vec::new();
        }
        let live: HashSet<&str> = self
            .sessions
            .iter()
            .filter(|s| &s.host == host)
            .filter_map(|s| s.pool_session.as_deref())
            .collect();
        self.window_bindings
            .expected_without_window(host)
            .into_iter()
            .filter(|t| live.contains(t.as_str()))
            .collect()
    }

    // =============================================================================
    // The selected row, and acting on it
    // =============================================================================

    /// Focus (or attach to) the currently selected session — the shared body
    /// behind `Enter`, a row double-click, and the `Ctrl-<digit>` selector, so
    /// all three make the same decision. `focus_or_attach` resolves a remote
    /// session's local ssh-attach window (and attaches a running remote we
    /// aren't attached to yet); the follow-up bell is cleared when an action is
    /// produced, like `Enter`.
    pub(super) fn focus_selected(&mut self) -> Option<Action> {
        if self.launches.selected().is_some() {
            self.launches.request_activation();
            return None;
        }
        let s = self.selected_session()?;
        let action = self.focus_or_attach(&s);
        if action.is_some()
            && let Some(key) = self.selected_key()
        {
            self.clear_follow_up(key);
        }
        action
    }

    /// Re-point the cursor at `key`'s row and re-decide what `Enter` should do
    /// on it — the retry half of the focus-failure path.
    ///
    /// Finding the row by **identity** rather than reusing the old index is the
    /// whole point: the retry runs after a prune, detachment is a sort key, so
    /// the row the user acted on has usually just sunk to the detached tier and
    /// its old index now belongs to some other session. Re-deciding by index
    /// would attach a window to whichever row slid into that slot.
    pub(super) fn refocus_key(&mut self, key: &FlagKey) -> Option<Action> {
        let idx = self
            .visible_sessions()
            .iter()
            .position(|s| matches_key(s, key))?;
        self.select_table_row(launch::TableRow::Session(idx));
        let s = self.selected_session()?;
        self.focus_or_attach(&s)
    }

    pub(super) fn selected_cwd(&self) -> Option<String> {
        self.launches
            .selected()
            .map(|p| p.request.window.cwd.clone())
            .or_else(|| self.selected_session_ref().map(|s| s.cwd.clone()))
    }

    pub(super) fn selected_host(&self) -> Option<&HostId> {
        self.launches
            .selected()
            .map(|p| &p.request.window.host)
            .or_else(|| self.selected_session_ref().map(|s| &s.host))
    }

    /// The selected session's flag-map key (host + pid).
    pub(super) fn selected_key(&self) -> Option<FlagKey> {
        self.selected_session_ref().map(flag_key)
    }

    #[cfg(test)]
    pub(super) fn selected_pid(&self) -> Option<u32> {
        self.selected_key().map(|k| k.1)
    }

    /// Clear the follow_up flag for `key` (no-op if it isn't set). The table
    /// cursor *follows this session* to wherever the re-sort floats it: this is
    /// the `Enter`/focus path, so the user is acting on this very session (they
    /// just focused its window) and expects to stay pointed at it, not to be
    /// bumped onto the next attention row. Clearing the bell drops the session
    /// from the attention rank to the idle rank, so it slides down the list —
    /// we re-select it by key at its new index.
    pub(super) fn clear_follow_up(&mut self, key: FlagKey) {
        if !self.is_follow_up(&key) {
            return;
        }
        // The row drops from the attention rank to the idle rank and slides
        // down; the cursor goes with it rather than staying at an index that
        // now names whichever row rose into it.
        self.update_flags(key.clone(), Cursor::FollowSession, |f| f.follow_up = false);
        // Through the same persistence path as the `i` toggle: a clear that
        // only landed locally was undone by the owning host's stale sidecar on
        // the very next reload, which is what made a pooled row's bell
        // impossible to put out by focusing it.
        self.persist_flags([key]);
        // Persist the flag change into the restart snapshot too, so a crash
        // before the next reload doesn't restore the stale flag on recovery.
        self.save_session_snapshot();
    }

    /// The session sitting just after the selected row, or just before it when
    /// the selection is last. Read *before* a mutation, to name the row the
    /// cursor should advance to once the selected one re-sorts away
    /// ([`Cursor::Follow`]).
    fn neighbor_of_selected(&self) -> Option<FlagKey> {
        let idx = self.table_state.selected()?;
        let visible = self.visible_sessions();
        visible
            .get(idx + 1)
            .or_else(|| idx.checked_sub(1).and_then(|p| visible.get(p)))
            .map(|s| flag_key(s))
    }

    /// Re-anchor the table cursor on `key`'s row at its (possibly new) index,
    /// clamping when that session is no longer visible.
    ///
    /// The list is sorted, so any mutation that changes a **sort key** slides
    /// rows past a cursor that is only an index — the index survives, the
    /// session it names does not. Every caller that changes one and wants the
    /// user to keep pointing at the same session goes through here. Two do:
    /// clearing a follow-up bell drops a row from the attention rank to the
    /// idle rank, and binding or retiring a window flips `is_detached_row`,
    /// which sorts a row into (or out of) the detached tier at the bottom.
    pub(super) fn reselect(&mut self, key: &FlagKey) {
        match self
            .visible_sessions()
            .iter()
            .position(|s| matches_key(s, key))
        {
            Some(idx) => self.table_state.select(Some(idx)),
            None => self.clamp_selection(),
        }
    }

    pub(super) fn toggle_session_flag(&mut self, flag: SessionFlag) {
        let Some(key) = self.selected_key() else {
            return;
        };
        // `pid` (a copy) labels the status line; `key` keys flags.
        let pid = key.1;
        let was = self.flags_of(&key);
        // Every flag is a sort key, and this one operation wants different
        // cursor policies depending on which way it's going — which is exactly
        // why `mark_dirty` makes the choice explicit instead of assuming one.
        // Decided here, before the toggle, because the clearing arm needs the
        // pre-mutation order to name its target.
        let cursor = match flag {
            // Clearing needs-input drops the row out of the attention tier, so
            // don't ride it down — advance to the session that sat just after
            // it (or just before, when it sat at the end). Falls back to the row
            // itself when it has no neighbour.
            SessionFlag::FollowUp if was.follow_up => {
                Cursor::Follow(self.neighbor_of_selected().unwrap_or_else(|| key.clone()))
            }
            // Pin / marking needs-input: the row floats up and the cursor rides
            // with it, so the user stays on what they just flagged.
            _ => Cursor::FollowSession,
        };
        let now_on = match flag {
            SessionFlag::Pin => {
                let on = !was.pinned;
                let seq = if on {
                    self.next_pin_seq = self.next_pin_seq.wrapping_add(1);
                    self.next_pin_seq
                } else {
                    0
                };
                self.update_flags(key.clone(), cursor, move |f| {
                    f.pinned = on;
                    f.pin_seq = seq;
                });
                on
            }
            SessionFlag::FollowUp => {
                let on = !was.follow_up;
                self.update_flags(key.clone(), cursor, |f| {
                    f.follow_up = on;
                });
                on
            }
        };

        // All flag writes use the owning backend, including direct-local rows.
        self.persist_flags([key.clone()]);
        if matches!(flag, SessionFlag::Pin) && key.0.is_local() {
            self.save_overrides();
        }

        // No cursor work here: the `Cursor` handed to `update_flags` above
        // already placed it, which is the point of routing the policy through
        // `mark_dirty` rather than re-deriving a target after the fact.
        let label = match (flag, now_on) {
            (SessionFlag::Pin, true) => "Pinned",
            (SessionFlag::Pin, false) => "Unpinned",
            (SessionFlag::FollowUp, true) => "Marked needs input",
            (SessionFlag::FollowUp, false) => "Cleared needs input",
        };
        self.set_status(format!("{label} session {pid}"), false);
        // Persist the flag change into the restart snapshot too, so a crash
        // before the next reload doesn't restore the stale flag on recovery.
        self.save_session_snapshot();
    }

    /// Jump to the next session that needs attention (approval, decision, or
    /// needs-input). Pressing again cycles through all such sessions, wrapping
    /// around to the first one after the last.
    ///
    /// **Detached rows are not targets.** `s` is a "take me to the work waiting
    /// on me" key, and the work on a row with no window here can't be done from
    /// here: the prompt is unanswerable until the row is attached, so landing
    /// the cursor on it costs a keypress and gives back nothing. It is the same
    /// argument that sinks the row to its own tier in `compute_visible_indices`
    /// — the two now agree. When *only* detached rows want attention the key
    /// says so rather than claiming nothing does, since the icons on screen say
    /// otherwise.
    pub(super) fn jump_to_next_attention(&mut self) {
        let visible = self.visible_sessions();
        let current = if self.launches.selected().is_some() {
            usize::MAX
        } else {
            self.table_state.selected().unwrap_or(usize::MAX)
        };
        let mut skipped_detached = false;
        let attention_indices: Vec<usize> = visible
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if !self.is_attention_row(s) {
                    return false;
                }
                if self.is_detached_row(s) {
                    skipped_detached = true;
                    return false;
                }
                true
            })
            .map(|(i, _)| i)
            .collect();
        if attention_indices.is_empty() {
            // "No sessions need attention" is a claim about every visible row,
            // and it is only true of rows whose backend could have told us.
            // A backend with no approval gate (`AgentCapabilities::approval_gate`
            // — Pi, which has no per-tool prompt at all) renders a session
            // blocked on the user identically to one that is working, so name it
            // rather than let the sweep read as exhaustive. The same treatment
            // `RefreshPreview` gives a terminal that cannot read a window.
            let mut blind: Vec<&'static str> = visible
                .iter()
                // Only backends this build knows: `Unknown` reports no gate
                // either, but that is ignorance rather than the agent's limit,
                // and naming it would state the opposite of what we know.
                .filter(|s| {
                    AgentKind::ALL.contains(&s.agent) && !s.agent.capabilities().approval_gate
                })
                .map(|s| s.agent.label())
                .collect();
            blind.sort_unstable();
            blind.dedup();
            self.set_status(
                if skipped_detached {
                    "Only detached sessions need attention".to_string()
                } else if blind.is_empty() {
                    "No sessions need attention".to_string()
                } else {
                    format!(
                        "No sessions need attention — {} has no approval prompt to report, so a \
                         blocked one there looks busy",
                        blind.join(" and ")
                    )
                },
                false,
            );
            return;
        }
        // Pick the first attention index strictly after current, or wrap to the first.
        let next = attention_indices
            .iter()
            .find(|&&i| i > current)
            .or_else(|| attention_indices.first())
            .copied()
            .unwrap();
        if next == current {
            self.set_status("Only one session needs attention".to_string(), false);
            return;
        }
        self.select_table_row(launch::TableRow::Session(next));
    }

    /// Select the N-th displayed row, including pending launches (0-indexed).
    /// Returns None always —
    /// pure cursor move, no Kitty interaction.
    pub(super) fn select_visible_by_index(&mut self, idx: usize) -> Option<Action> {
        if let Some(row) = self.ranked_table_rows().into_iter().nth(idx) {
            self.select_table_row(row);
        }
        None
    }

    /// Select the N-th displayed row (0-indexed) and focus (or attach to) it,
    /// clearing the follow_up flag like Enter does. Routes through
    /// `focus_selected`, so a running remote row with no local window attaches
    /// over ssh exactly as Enter would. Returns None when the index is out of
    /// range or the session has nothing to focus/attach.
    pub(super) fn focus_visible_by_index(&mut self, idx: usize) -> Option<Action> {
        let row = self.ranked_table_rows().into_iter().nth(idx)?;
        self.select_table_row(row);
        self.focus_selected()
    }

    // =============================================================================
    // Restart
    // =============================================================================

    /// Build a restart spec for any status, provided a live session id is known.
    /// Selected restart surfaces the error; restart-all skips missing ids.
    pub(super) fn restart_spec_for(&self, s: &LauncherState) -> Result<RestartSpec, &'static str> {
        // Restart is kill + reopen **on the row's own host** — the seam already
        // carries `resume: (session_id, fork)`, so the old local-only gate was
        // never a limitation of the design, just a gap in the plumbing (§9).
        // A remote restart lands in that host's pool and auto-attaches like any
        // open.
        let Some(session_id) = self.index_of(s).live_session_id(s).map(str::to_string) else {
            // Not "yet": nothing promises the id ever arrives — a backend can
            // lose its id path wholesale (opencode's first cut named none) —
            // so the message states what is known rather than promising a wait.
            return Err("Cannot restart: no session id known for this session");
        };
        Ok(RestartSpec {
            agent: s.agent,
            host: s.host.clone(),
            key: s.key(),
            // `None` for a detached pooled session: there is no local window to
            // close, and the old pty is torn down by the kill on its own host.
            window_id: self.window_id_for_session(s),
            window_pid: self.window_process_pid(s),
            cwd: s.cwd.clone(),
            session_id,
            flags: self.flags_of(&flag_key(s)),
            // User-initiated restart of a live session: tear the old child +
            // window down once the replacement launches.
            kill_old: true,
        })
    }

    /// Queue a confirmation to restart the currently-selected session. Returns
    /// without queuing if no session is selected or no live session id is known.
    pub(super) fn request_restart_selected(&mut self) {
        let Some(s) = self.selected_session() else {
            return;
        };
        // Surface missing metadata directly from the spec builder.
        let spec = match self.restart_spec_for(&s) {
            Ok(spec) => spec,
            Err(reason) => {
                self.set_status(reason.to_string(), true);
                return;
            }
        };
        // Clip to the table's name budget so the prompt matches the row label
        // (the panels that can afford the full name show it untruncated).
        let name = format::truncate_str(
            &format::session_display_name(&s, self.index_of(&s), &self.random_names),
            crate::config::get().ui.table.name_truncate,
        );
        self.confirm_action(
            format!("Restart session \"{name}\"?"),
            "restart",
            Action::RestartSession(spec),
        );
    }

    /// Queue a confirmation to restart every session with a known live id.
    pub(super) fn request_restart_all(&mut self) {
        if self.sessions.is_empty() {
            self.set_status("No sessions to restart".to_string(), false);
            return;
        }
        let specs: Vec<RestartSpec> = self
            .sessions
            .iter()
            .filter_map(|s| self.restart_spec_for(s).ok())
            .collect();
        if specs.is_empty() {
            self.set_status(
                "No restartable sessions (need session id)".to_string(),
                true,
            );
            return;
        }
        let n = specs.len();
        let noun = plural_sessions(n);
        self.confirm_restart_all(specs, format!("Restart all {n} {noun}?"));
    }

    /// Queue a confirmation whose Yes restarts every session in `specs`.
    /// Shared by `request_restart_all` and `prompt_restart_missing` (each supplies
    /// its own prompt wording) so the confirmation construction lives once.
    fn confirm_restart_all(&mut self, specs: Vec<RestartSpec>, prompt: String) {
        self.confirm_action(prompt, "restart", Action::RestartAll { sessions: specs });
    }

    pub(super) fn confirm_action(&mut self, prompt: String, accept: &'static str, action: Action) {
        self.confirmation = Some(confirm::Confirmation::question(
            "Confirm",
            prompt,
            accept,
            ConfirmAction::Run(action),
        ));
    }

    // =============================================================================
    // The resume picker
    // =============================================================================

    /// Titles carry the task; metadata leads with the agent and keeps the
    /// directory readable. The host is already pinned above this scoped list.
    fn resume_candidate_item(&self, host: &HostId, c: &ResumeCandidate) -> PickerItem {
        // Title precedence:
        // 1. Custom title from the transcript (e.g. user's rename).
        // 2. The session's name in the agent's session manifest.
        // 3. First real user prompt from the transcript.
        // 4. Synthetic `(session XXXXXXXX)` fallback.
        let saved_name = self
            .index_for(host)
            .by_session_id
            .get(&c.session_id)
            .cloned();
        let primary = c
            .custom_title
            .clone()
            .or_else(|| saved_name.clone())
            .or_else(|| c.first_prompt.clone())
            .unwrap_or_else(|| {
                format!(
                    "(session {})",
                    c.session_id.chars().take(8).collect::<String>(),
                )
            });
        let ago = format_relative_time(c.mtime);
        let cwd_short = self.shorten_path(&c.cwd).into_owned();
        let readable = Style::default().remove_modifier(Modifier::DIM);
        let mut metadata = vec![
            Span::styled(
                c.agent.label(),
                readable.fg(crate::config::get().colors.ui.title_fg),
            ),
            Span::raw(format!("  ·  {ago} ago  ·  ")),
            Span::styled(cwd_short, readable),
        ];
        if let Some(b) = c.git_branch.as_deref() {
            metadata.push(Span::raw(format!("  ·  {b}")));
        }
        // Filter against title + saved name + cwd + branch + agent + host
        // so users can search by any of them — saved names aren't shown for
        // entries that already have a custom title or first prompt, but they're
        // still useful for filtering.
        let filter_text = format!(
            "{} {} {} {} {} {} {}",
            primary,
            saved_name.as_deref().unwrap_or(""),
            c.first_prompt.as_deref().unwrap_or(""),
            c.cwd,
            c.git_branch.as_deref().unwrap_or(""),
            c.agent.label(),
            host.0,
        );
        PickerItem::new(primary)
            .with_primary_style(Style::default().bold())
            .with_secondary(Line::from(metadata))
            .with_filter_text(filter_text)
    }

    /// Open the resume-session picker populated from the given candidates.
    /// Builds each `PickerItem`'s filter text from title + cwd + branch so the
    /// telescope-style filter matches the same fields the old direct filter did.
    pub(super) fn open_resume_picker(&mut self, host: HostId, candidates: Vec<ResumeCandidate>) {
        let items: Vec<PickerItem> = candidates
            .iter()
            .map(|c| self.resume_candidate_item(&host, c))
            .collect();

        let mut picker = Picker::new(resume_picker_title(&host), items)
            .with_placeholder("Search by title, path, or branch…")
            .with_size(80, 80);
        picker.item_spacing = 1;
        self.picker = Some(ActivePicker {
            picker,
            kind: PickerKind::Resume {
                host,
                agent_filter: None,
                candidates,
            },
        });
        self.input_mode = InputMode::Picker;
        self.set_resume_agent_filter(None);
    }

    /// Repopulate the open resume picker for a different host — the `Ctrl-h`
    /// switch, the exact analog of `Ctrl-t`'s agent switch in the workdir
    /// picker. Scoping to one host at a time is what replaced the cross-host
    /// union (§9), so the list's scope is always readable in the title.
    pub(super) fn reseed_resume_picker(&mut self, host: HostId, candidates: Vec<ResumeCandidate>) {
        let agent_filter = match self.picker.as_ref().map(|active| &active.kind) {
            Some(PickerKind::Resume { agent_filter, .. }) => *agent_filter,
            _ => return,
        };
        let items: Vec<PickerItem> = candidates
            .iter()
            .map(|c| self.resume_candidate_item(&host, c))
            .collect();
        if let Some(active) = self.picker.as_mut() {
            active.picker.title = resume_picker_title(&host);
            active.picker.items = items;
            active.picker.set_text("");
            active.kind = PickerKind::Resume {
                host,
                agent_filter,
                candidates,
            };
        }
        self.set_resume_agent_filter(agent_filter);
    }

    /// Scope the loaded inventory without changing its indices: submission
    /// still resolves the original candidate after either filter is applied.
    pub(super) fn set_resume_agent_filter(&mut self, filter: Option<AgentKind>) {
        let Some(active) = self.picker.as_mut() else {
            return;
        };
        let PickerKind::Resume {
            agent_filter,
            candidates,
            ..
        } = &mut active.kind
        else {
            return;
        };
        let filtered = active.picker.filtered();
        let selected = filtered.get(active.picker.cursor).copied();
        *agent_filter = filter;
        let limit = crate::config::get().launcher.resume_list_limit;
        let mut matched = 0;
        for (item, candidate) in active.picker.items.iter_mut().zip(candidates) {
            let matches = filter.is_none_or(|agent| agent == candidate.agent);
            if matches {
                matched += 1;
            }
            item.hidden = !matches || matched > limit;
        }
        active.picker.cursor = active
            .picker
            .filtered()
            .iter()
            .position(|index| Some(*index) == selected)
            .unwrap_or(0);
        self.refresh_picker_status_bar();
    }

    pub(super) fn selected_resume(&self) -> Option<(HostId, ResumeCandidate)> {
        let active = self.picker.as_ref()?;
        let PickerKind::Resume {
            host, candidates, ..
        } = &active.kind
        else {
            return None;
        };
        let filtered = active.picker.filtered();
        let index = filtered.get(active.picker.cursor.min(filtered.len().saturating_sub(1)))?;
        Some((host.clone(), candidates.get(*index)?.clone()))
    }

    /// Mark the open picker as still fetching its items (or done). Only affects
    /// the empty-list message and the footer's trailing note — the picker stays
    /// interactive throughout, which is the whole point of loading off the UI
    /// thread.
    pub(super) fn set_picker_loading(&mut self, loading: bool) {
        if let Some(active) = self.picker.as_mut() {
            active.picker.loading = loading;
        }
        self.refresh_picker_status_bar();
    }

    /// Rebuild the open picker's top status line from its kind. Called
    /// wherever the values it shows can change: opening, `Ctrl-t`, `Ctrl-h`, and
    /// the arrival of an async item list.
    ///
    /// Only the two pickers that carry per-launch settings get one — the rest
    /// have nothing to say that their title doesn't already.
    pub(super) fn refresh_picker_status_bar(&mut self) {
        let cfg = crate::config::get();
        let ui = &cfg.colors.ui;
        let dim = Style::default().add_modifier(Modifier::DIM);
        let value = Style::default().fg(ui.title_fg).bold();
        let host_span = |app: &Self, host: &HostId| {
            Span::styled(format!("{} {}", app.host_icon(host), host.0), value)
        };
        let Some(active) = self.picker.as_ref() else {
            return;
        };
        let spans: Vec<Span<'static>> = match &active.kind {
            PickerKind::Workdir {
                agent,
                host,
                worktree,
                ..
            } => {
                let mut spans = vec![
                    Span::styled(" Agent ", dim),
                    Span::styled(agent.label().to_string(), value),
                ];
                // The host half only exists when there's more than one to be on.
                if self.backends.len() > 1 {
                    spans.push(Span::styled("   Host ", dim));
                    spans.push(host_span(self, host));
                }
                // Shown only when armed, and only where it's possible. An
                // agent without worktrees says nothing rather than showing a
                // permanent "off" for a thing it can't do.
                if let Some(arm) = worktree.as_ref().filter(|_| agent.capabilities().worktrees) {
                    spans.push(Span::styled("   Worktree ", dim));
                    let name = arm.name.text();
                    if arm.naming {
                        // A block cursor, since the real one sits in the path
                        // input below and can't be in two places.
                        spans.push(Span::styled(name.to_string(), value));
                        spans.push(Span::styled("▏", value));
                        spans.push(Span::styled(" Enter done  Esc cancel", dim));
                    } else if name.trim().is_empty() {
                        // Named by the agent, so say that rather than showing an
                        // empty value that reads like a field we failed to fill.
                        spans.push(Span::styled("auto-named".to_string(), value));
                    } else {
                        spans.push(Span::styled(name.trim().to_string(), value));
                    }
                }
                spans
            }
            PickerKind::Resume {
                host, agent_filter, ..
            } => {
                let mut spans = vec![
                    Span::styled(" Agent ", dim),
                    Span::styled(agent_filter.map_or("All", AgentKind::label), value),
                    Span::styled("   Host ", dim),
                    host_span(self, host),
                ];
                if active.picker.loading && !active.picker.items.is_empty() {
                    spans.push(Span::styled("   Refreshing…", dim));
                }
                spans
            }
            _ => Vec::new(),
        };
        if let Some(active) = self.picker.as_mut() {
            active.picker.status_bar = (!spans.is_empty()).then(|| Line::from(spans));
        }
    }

    // =============================================================================
    // The move-to-tab picker
    // =============================================================================

    /// Open the move-window-to-tab picker. The trailing `[New Tab]` entry is
    /// synthetic — selecting it maps to the Kitty `new` target.
    pub(super) fn open_move_tab_picker(&mut self, window_id: WindowId, tabs: Vec<TabInfo>) {
        let mut items: Vec<PickerItem> = tabs
            .iter()
            .map(|t| {
                let star = if t.is_focused { " *" } else { "" };
                let primary = format!("{}{star}", t.title);
                let secondary = format!(
                    "{} window{}",
                    t.window_count,
                    if t.window_count == 1 { "" } else { "s" }
                );
                // `with_secondary` no longer folds into the filter, so match the
                // old "primary + secondary" filter text explicitly (the window
                // count stays searchable, e.g. filtering by tab title).
                let filter = format!("{primary} {secondary}");
                PickerItem::new(primary)
                    .with_secondary(secondary)
                    .with_filter_text(filter)
            })
            .collect();
        items.push(PickerItem::new("[New Tab]"));

        let picker = Picker::new("Move to Tab", items)
            .with_placeholder("Filter tabs…")
            .with_size(60, 60);
        self.picker = Some(ActivePicker {
            picker,
            kind: PickerKind::MoveTab { window_id, tabs },
        });
        self.input_mode = InputMode::Picker;
    }

    // =============================================================================
    // Moving the cursor, and the preview
    // =============================================================================

    pub(super) fn select_next(&mut self) {
        self.move_table_selection(true);
    }

    pub(super) fn select_prev(&mut self) {
        self.move_table_selection(false);
    }

    fn move_table_selection(&mut self, forward: bool) {
        let rows = self.ranked_table_rows();
        if rows.is_empty() {
            return;
        }
        let selected = self.selected_table_row();
        let i = rows
            .iter()
            .position(|row| Some(row) == selected.as_ref())
            .map_or(0, |i| {
                if forward {
                    (i + 1).min(rows.len() - 1)
                } else {
                    i.saturating_sub(1)
                }
            });
        self.select_table_row(rows[i].clone());
    }

    pub(super) fn scroll_preview_up(&mut self) {
        let max = self.preview_max_scroll();
        self.preview_scroll = (self.preview_scroll + 8).min(max);
    }

    pub(super) fn scroll_preview_down(&mut self) {
        self.preview_scroll = self.preview_scroll.saturating_sub(8);
    }

    pub(super) fn scroll_preview_left(&mut self) {
        self.preview_h_scroll = self.preview_h_scroll.saturating_sub(8);
    }

    /// Schedule a re-fetch of the current preview window. Goes through the
    /// same debounce path as a selection change, so rapid triggers (e.g. a
    /// burst of FocusGained events) coalesce into a single fetch.
    pub(super) fn request_preview_refresh(&mut self) {
        if self.preview_dirty_since.is_none() {
            self.preview_dirty_since = Some(Instant::now());
        }
    }

    /// Whether the periodic preview auto-refresh should fire: the backend can
    /// capture at all, the dashboard has terminal focus (no `kitten @ get-text`
    /// churn while the user is
    /// away), the panel is visible and showing a live window, the selected
    /// session is busy (an at-rest session produces no new output to fetch;
    /// once a reload shows it busy again the timer resumes, and the fetch
    /// fires immediately since `preview_fetched_at` is stale by then), the
    /// user is following the live tail (any scroll offset means they're reading
    /// history — a refresh would yank the buffer out from under them), and
    /// the last fetch attempt is older than `interval`. A zero `interval`
    /// disables the timer.
    pub(super) fn wants_preview_auto_refresh(&self, interval: Duration) -> bool {
        !interval.is_zero()
            && self.capabilities.capture
            && self.focused
            && self.preview_visible
            && self.preview_window_id.is_some()
            && self.preview_scroll == 0
            && self.preview_h_scroll == 0
            && self
                .selected_session_ref()
                .is_some_and(|s| s.status.is_busy())
            && self
                .preview_fetched_at
                .is_some_and(|t| t.elapsed() >= interval)
    }

    /// Set or clear the cached preview text, invalidating the parsed-lines
    /// cache so the next `draw_preview` re-parses ANSI from the new content,
    /// and stamping/clearing `preview_updated_at` for the staleness label.
    /// `preview_updated_at` tracks when the content last actually *changed*, so
    /// a byte-identical re-fetch leaves the timestamp alone — otherwise a
    /// busy-but-stalled session's auto-refresh would keep resetting the age and
    /// the "updated <age> ago" label would never appear. Returns whether the
    /// previous value was `Some`.
    pub(super) fn set_preview_text(&mut self, text: Option<String>) -> bool {
        let was_some = self.preview_text.is_some();
        match &text {
            // Only re-stamp when the content differs from what's displayed.
            Some(t) if self.preview_text.as_deref() != Some(t.as_str()) => {
                self.preview_updated_at = Some(Instant::now());
            }
            Some(_) => {} // identical content: leave the age growing.
            None => self.preview_updated_at = None,
        }
        self.preview_text = text;
        self.preview_lines = None;
        self.preview_max_width = 0;
        was_some
    }

    /// Staleness label for the preview title: `Some("updated <1m ago")` /
    /// `Some("updated 3m ago")` once the displayed content is older than
    /// `thresholds.preview_stale_secs` (0 shows it whenever content is
    /// present). `None` while fresh or while nothing is displayed. Minute
    /// resolution, same rule as the table's "Updated" column. The run loop
    /// redraws whenever this string changes, so the age keeps ticking on an
    /// otherwise idle dashboard.
    pub(super) fn preview_age_label(&self) -> Option<String> {
        let age = self.preview_updated_at?.elapsed().as_secs();
        let threshold = crate::config::get().thresholds.preview_stale_secs;
        (age >= threshold).then(|| format!("updated {} ago", format_coarse_age(age)))
    }

    pub(super) fn scroll_preview_right(&mut self) {
        self.preview_h_scroll = self.preview_h_scroll.saturating_add(8);
    }

    pub(super) fn preview_max_scroll(&self) -> usize {
        match self.preview_text.as_deref() {
            Some(raw) => raw.lines().count().saturating_sub(4),
            None => 0,
        }
    }

    // =============================================================================
    // The workdir picker
    // =============================================================================

    /// Open the workdir picker: recent cwds as suggestions, free-form path
    /// entry via the text input, Tab for filesystem completion. The typed path
    /// is itself a ranked row (see [`App::sync_workdir_picker_list`]). Where the
    /// new session lands is decided at spawn time by the current
    /// [`SessionsLayout`] (`resolve_spawn_target`), not by the selected window.
    pub(super) fn open_workdir_picker(&mut self) {
        self.workdir_generation = self.workdir_generation.wrapping_add(1);
        // Start from the focused row, including a launch still in progress.
        // Saved defaults apply only when the dashboard has no selection.
        let host = self
            .selected_host()
            .cloned()
            .unwrap_or_else(|| self.default_host_or_local());
        let agent = self
            .launches
            .selected()
            .map(|p| p.request.agent)
            .or_else(|| self.selected_session_ref().map(|s| s.agent))
            .unwrap_or(self.new_session_agent);
        let cwd = self
            .selected_cwd()
            .filter(|cwd| !cwd.is_empty())
            .map(|cwd| self.shorten_path(&cwd).into_owned());
        let session_dir = cwd.clone().map(|cwd| (host.clone(), cwd));
        let picker = Picker::new("", Vec::new())
            .with_placeholder("Type a path or pick a recent one…")
            .with_size(70, 70)
            .with_free_input(true)
            .with_tab_completion(true);
        self.picker = Some(ActivePicker {
            picker,
            // Worktrees start off on every launch. There is no persisted
            // default for it on purpose: the agent/host defaults answer "what
            // do I usually use", while isolation answers "is *this* task one
            // that should not touch my checkout" — a question with a different
            // answer nearly every time.
            kind: PickerKind::Workdir {
                agent,
                host,
                session_dir,
                worktree: None,
                pinned: cwd,
            },
        });
        self.sync_workdir_picker_list();
        self.preselect_workdir();
        self.input_mode = InputMode::Picker;
        self.refresh_picker_status_bar();
    }

    /// Build picker items for a list of cwds. The strings are already in the
    /// host-canonical `~` form (§3) — the wire *is* the display form — so there
    /// is nothing to collapse and no host `$HOME` to know. Directory marks now
    /// key on that same form, which is why the same repo path on two machines
    /// shares its icon.
    fn workdir_item(&self, cwd: &str) -> PickerItem {
        let mut item = PickerItem::new(cwd.to_string())
            .with_filter_text(cwd.to_string())
            .with_payload(cwd.to_string());
        if self.directory_marks.contains_key(cwd.trim_end_matches('/')) {
            let (icon, color, _) = self.effective_dir_mark(cwd);
            item = item.with_prefix(icon, color);
        }
        item
    }

    /// Recents plus the typed path, ranked by match quality then recency.
    ///
    /// The typed path is always a row when the input is non-empty and isn't
    /// already a recent, so Enter never submits something that isn't on the
    /// list. Ranking is what disambiguates: a typed path that *is* a directory
    /// (or looks like a path, on a remote we refuse to stat per keystroke)
    /// ranks as an exact/basename candidate; a bare name we haven't confirmed
    /// sits last, so typing `sys` still highlights `~/.system-config`.
    fn ranked_workdir_items(
        &self,
        recents: &[String],
        typed: &str,
        host: &HostId,
    ) -> Vec<PickerItem> {
        let n = recents.len() as i32;
        let mut items: Vec<PickerItem> = recents
            .iter()
            .enumerate()
            .map(|(i, cwd)| {
                let recency = n - i as i32;
                let score = if typed.is_empty() {
                    recency
                } else {
                    workdir_match_quality(typed, cwd) * 1000 + recency
                };
                self.workdir_item(cwd).with_score(score)
            })
            .collect();

        if !typed.is_empty() {
            let path = canonicalize_typed_workdir(typed);
            let dup = recents
                .iter()
                .any(|r| r.trim_end_matches('/') == path.trim_end_matches('/'));
            if !dup {
                // Cheap local stat only — never an RTT on a keystroke (§9).
                // Remote: a path-like query ranks as a candidate without
                // asking the host; a bare name sits last.
                let known_dir = self.persistence.is_none()
                    && self.is_direct_local(host)
                    && (self.dir_exists)(&cm_core::paths::expand_home(&path, &self.home_dir));
                let candidate = known_dir
                    || ((self.persistence.is_some() || !self.is_direct_local(host))
                        && typed_looks_like_path(typed));
                let score = if candidate {
                    workdir_match_quality(typed, &path) * 1000
                } else {
                    0
                };
                items.push(self.workdir_item(&path).with_score(score));
            }
        }

        items.sort_by_key(|item| std::cmp::Reverse(item.score));
        items
    }

    /// Rebuild the open workdir picker's rows from recents plus the typed path.
    /// Cursor is only clamped, not reset — callers that change the text already
    /// zero it, and `Ctrl-d` wants to keep its place.
    pub(super) fn sync_workdir_picker_list(&mut self) {
        let Some(active) = self.picker.as_ref() else {
            return;
        };
        let PickerKind::Workdir {
            host, session_dir, ..
        } = &active.kind
        else {
            return;
        };
        let host = host.clone();
        let session_dir = session_dir.clone();
        let typed = active.picker.input.text().to_string();
        let mut recents = self.host_recent_dirs(&host);
        if let Some((session_host, cwd)) = session_dir
            && session_host == host
            && !recents
                .iter()
                .any(|recent| recent.trim_end_matches('/') == cwd.trim_end_matches('/'))
        {
            recents.push(cwd);
        }
        let items = self.ranked_workdir_items(&recents, typed.trim(), &host);
        if let Some(active) = self.picker.as_mut() {
            active.picker.items = items;
            let n = active.picker.filtered().len();
            if n == 0 {
                active.picker.cursor = 0;
            } else if active.picker.cursor >= n {
                active.picker.cursor = n - 1;
            }
        }
    }

    /// Settle the workdir picker's cursor on its pinned dir.
    /// Run on open, after every `Ctrl-h` re-seed, and when a host's directory
    /// inventory arrives in the background.
    ///
    /// The focused directory is offered on its original host even without a
    /// recent entry. On another host, resolve the pin only against that host's
    /// list: the same spelling need not name an existing directory there.
    pub(super) fn preselect_workdir(&mut self) {
        let Some(active) = self.picker.as_ref() else {
            return;
        };
        let PickerKind::Workdir { pinned, .. } = &active.kind else {
            return;
        };
        let Some(key) = pinned.clone() else {
            return;
        };
        let Some(active) = self.picker.as_mut() else {
            return;
        };
        let items = &active.picker.items;
        if let Some(pos) = active.picker.filtered().iter().position(|&i| {
            items[i]
                .payload
                .as_deref()
                .is_some_and(|p| p.trim_end_matches('/') == key.trim_end_matches('/'))
        }) {
            active.picker.cursor = pos;
        }
    }

    /// Re-pin the workdir picker to whatever the cursor now sits on. Cursor
    /// movement is the one gesture that overrides the pin, precisely because it
    /// is the only one that *says a directory*: typing names a filter, and
    /// `Ctrl-h` names a host.
    pub(super) fn repin_workdir_from_cursor(&mut self) {
        let Some(active) = self.picker.as_mut() else {
            return;
        };
        if !matches!(active.kind, PickerKind::Workdir { .. }) {
            return;
        }
        let filtered = active.picker.filtered();
        let key = filtered
            .get(active.picker.cursor.min(filtered.len().saturating_sub(1)))
            .and_then(|&i| active.picker.items[i].payload.as_deref())
            .map(|p| p.trim_end_matches('/').to_string());
        if let PickerKind::Workdir { pinned, .. } = &mut active.kind {
            *pinned = key;
        }
    }

    /// The first panel row owns the default for `r`, and for `o` / `O` when
    /// no dashboard row is selected.
    /// A suspended or removed default falls back to this machine. A temporarily
    /// unreachable host still has a backend and retains its default status.
    pub(super) fn default_host_or_local(&self) -> HostId {
        self.extra_prefs
            .host_order
            .as_ref()
            .and_then(|order| order.first())
            .map(|label| HostId(label.clone()))
            .filter(|host| self.backend_for(host).is_some())
            .unwrap_or_else(|| self.backends[0].host_id())
    }

    /// Return cached rows immediately and fetch a missing remote inventory in
    /// the background. Even a nominally connected host can stop answering.
    pub(super) fn host_recent_dirs(&mut self, host: &HostId) -> Vec<String> {
        if self.is_direct_local(host) {
            return self.recent_cwds.clone();
        }
        if let Some(cached) = self.recent_dirs_cache.get(host) {
            return cached.clone();
        }
        let Some(backend @ Backend::Remote(remote)) = self.backend_for(host) else {
            return Vec::new();
        };
        if !backend.can_query_directories() {
            return Vec::new();
        }
        let remote = remote.clone();
        let owner = remote.clone();
        let generation = self.recent_dirs_generation.get(host).copied().unwrap_or(0);
        let host = host.clone();
        self.start_operation(
            format!("recent-dirs:{}:{generation}", host.0),
            format!("Loading directories…\n{}", host.0), None,
            async move { remote.recent_workdirs().await },
            move |app, cwds| {
                if !matches!(app.backend_for(&host), Some(Backend::Remote(current)) if std::sync::Arc::ptr_eq(current, &owner)) { return }
                if app.recent_dirs_generation.get(&host).copied().unwrap_or(0) != generation { return }
                app.recent_dirs_cache.insert(host.clone(), cwds);
                if matches!(app.picker.as_ref().map(|p| &p.kind), Some(PickerKind::Workdir { host: current, .. }) if current == &host) {
                    app.sync_workdir_picker_list();
                    // Keep the chosen directory as the host's rows arrive.
                    app.preselect_workdir();
                }
            },
        );
        Vec::new()
    }

    /// Whether `host` is served by the in-process backend — i.e. this machine,
    /// *not* under pooled-localhost (where it's reached through the daemon like
    /// any other host). The few places that legitimately differ — the in-memory
    /// recent-dir list and the picker's `Ctrl-d` delete — ask this rather than
    /// `is_local()`, which no longer answers the question.
    pub(super) fn is_direct_local(&self, host: &HostId) -> bool {
        matches!(self.backend_for(host), Some(Backend::Local(_)))
    }

    /// Record a launch's cwd into the recent list of the host it landed on. A
    /// remote (or pooled) host records its own directory on session open. Only the
    /// direct-local list is ours to write. Either way the cached copy is stale.
    pub(super) fn record_launch_cwd(&mut self, host: &HostId, cwd: &str) {
        if self.is_direct_local(host) {
            self.push_recent_cwd(cwd);
        }
        self.invalidate_recent_dirs(host);
    }

    /// Discard cached and pending lists when a host or its launch history changes.
    pub(super) fn invalidate_recent_dirs(&mut self, host: &HostId) {
        *self.recent_dirs_generation.entry(host.clone()).or_default() += 1;
        self.recent_dirs_cache.remove(host);
    }

    /// Runtime-free local completion for callers before background I/O starts.
    /// The interactive dashboard schedules local and remote completion workers.
    fn host_complete_path(&self, host: &HostId, prefix: &str) -> Vec<String> {
        let Some(backend) = self.backend_for(host) else {
            return Vec::new();
        };
        match backend {
            // In-process: no `block_in_place`, so it works outside a runtime too
            // (the unit tests call this directly).
            Backend::Local(local) => local.complete_path(prefix),
            Backend::Remote(_) => Vec::new(),
        }
    }

    /// Re-seed the open workdir picker for its currently-selected host: pull that
    /// host's recent dirs (cache-first, §9), rebuild the item list, and reset
    /// the input/cursor. Called after `Ctrl-h` changes the host so the picker
    /// always reflects the machine the launch will land on.
    pub(super) fn reseed_workdir_for_host(&mut self) {
        self.workdir_generation = self.workdir_generation.wrapping_add(1);
        if !matches!(
            self.picker.as_ref().map(|a| &a.kind),
            Some(PickerKind::Workdir { .. })
        ) {
            return;
        }
        self.workdir_completion = None;
        if let Some(active) = self.picker.as_mut() {
            // Clears the input, resets the item cursor, drops any stale error.
            active.picker.set_text("");
        }
        self.sync_workdir_picker_list();
        self.preselect_workdir();
    }

    /// Drop the highlighted recent-cwd from the workdir picker. Persists the
    /// shorter list and removes the matching item from the live picker so the
    /// user can keep deleting without reopening. No-op if the picker isn't a
    /// Workdir picker, the highlighted item has no cwd payload, or the
    /// filtered list is empty.
    ///
    /// The list belongs to the host the picker is targeting, so where the write
    /// lands follows the host and not locality: the in-process list for a
    /// direct-local backend, and for anything else — a remote box, or this
    /// machine under pooled-localhost — a `ForgetRecentDir` to the daemon that
    /// owns the file, mirrored into the per-host cache so the row goes on the
    /// keystroke rather than on the round trip.
    pub(super) fn delete_selected_recent_cwd_in_picker(&mut self) {
        let Some(active) = self.picker.as_mut() else {
            return;
        };
        let PickerKind::Workdir { host, .. } = &active.kind else {
            return;
        };
        let host = host.clone();
        let filtered = active.picker.filtered();
        if filtered.is_empty() {
            return;
        }
        let cursor = active.picker.cursor.min(filtered.len() - 1);
        let item_idx = filtered[cursor];
        let Some(payload) = active.picker.items[item_idx].payload.clone() else {
            return;
        };

        let key = if payload == "/" {
            payload
        } else {
            payload.trim_end_matches('/').to_string()
        };
        if !self.forget_recent_dir_on_host(&host, &key) {
            return;
        }

        if let Some(active) = self.picker.as_mut()
            && let PickerKind::Workdir { session_dir, .. } = &mut active.kind
            && session_dir.as_ref().is_some_and(|(session_host, cwd)| {
                session_host == &host && cwd.trim_end_matches('/') == key.trim_end_matches('/')
            })
        {
            *session_dir = None;
        }
        self.sync_workdir_picker_list();
        if let Some(active) = self.picker.as_mut() {
            let n = active.picker.filtered().len();
            active.picker.cursor = if n == 0 { 0 } else { cursor.min(n - 1) };
        }
    }

    /// Forget `key` from `host`'s recent working dirs, wherever that list lives.
    /// Returns whether the caller should now take the row off the picker.
    ///
    /// A direct-local backend's list is held in memory and written here. Any
    /// other host owns its own file, so the request goes over the wire and the
    /// cached copy is edited to match — the picker is drawn from that cache, so
    /// editing it *is* what makes the deletion visible. A host we can't reach
    /// refuses instead: dropping the row would be a promise the next re-seed
    /// takes straight back.
    fn forget_recent_dir_on_host(&mut self, host: &HostId, key: &str) -> bool {
        if self.is_direct_local(host) {
            let before = self.recent_cwds.len();
            self.recent_cwds
                .retain(|c| c.trim_end_matches('/') != key.trim_end_matches('/'));
            if self.recent_cwds.len() == before {
                return false;
            }
            self.save_recent_cwds();
            return true;
        }
        let Some(backend) = self.backend_for(host) else {
            return false;
        };
        if !backend.conn_state().is_connected() {
            return false;
        }
        backend.forget_recent_dir(key);
        if let Some(cached) = self.recent_dirs_cache.get_mut(host) {
            cached.retain(|c| c.trim_end_matches('/') != key.trim_end_matches('/'));
        }
        true
    }

    /// Tab-complete on the selected host's filesystem. Repeated Tab cycles
    /// through cached matches until the input changes.
    pub(super) fn complete_workdir_in_picker(&mut self) {
        let Some(active) = self.picker.as_ref() else {
            return;
        };
        let PickerKind::Workdir { host, .. } = &active.kind else {
            return;
        };
        let host = host.clone();
        let current = active.picker.input.text().to_string();

        // Cycle through the cached list if the current text is still one of its
        // members. This covers the usual "Tab, Tab, Tab" flow where the input
        // keeps matching the last-completed entry.
        if let Some(state) = self.workdir_completion.as_mut()
            && let Some(pos) = state.matches.iter().position(|m| *m == current)
        {
            state.index = (pos + 1) % state.matches.len();
            let next = state.matches[state.index].clone();
            if let Some(active) = self.picker.as_mut() {
                active.picker.set_text(&next);
            }
            self.sync_workdir_picker_list();
            return;
        }

        // Re-seed against the current prefix. Both the prefix we send and the
        // matches we get back are in the host-canonical `~` form (§3), so a `~`
        // resolves against the *host's* home with no home ever reaching the
        // client. Completion is inherently a live filesystem read, so this one
        // crosses the wire in a background operation.
        if self.persistence.is_some() && self.is_direct_local(&host) {
            let prefix = current.clone();
            self.start_operation(
                format!("complete:{}:{current}", host.0),
                format!("Completing directory…\n{current}"),
                None,
                async move {
                    tokio::task::spawn_blocking(move || {
                        cm_core::backend::LocalBackend::new().complete_path(&prefix)
                    })
                    .await
                    .map_err(anyhow::Error::from)
                },
                move |app, matches| {
                    app.apply_workdir_completion(&host, &current, matches);
                },
            );
            return;
        }
        if let Some(Backend::Remote(remote)) = self.backend_for(&host) {
            let remote = remote.clone();
            let owner = remote.clone();
            let prefix = current.clone();
            self.start_operation(
                format!("complete:{}:{current}", host.0),
                format!("Completing directory…\n{}: {current}", host.0),
                None,
                async move { remote.complete_workdir(prefix).await },
                move |app, matches| {
                    if !matches!(app.backend_for(&host), Some(Backend::Remote(current)) if std::sync::Arc::ptr_eq(current, &owner)) { return }
                    app.apply_workdir_completion(&host, &current, matches);
                },
            );
            return;
        }
        let matches = self.host_complete_path(&host, &current);
        if matches.is_empty() {
            return;
        }

        if let Some(active) = self.picker.as_mut() {
            active.picker.set_text(&matches[0]);
        }
        self.workdir_completion = Some(WorkdirCompletion { matches, index: 0 });
        self.sync_workdir_picker_list();
    }

    fn apply_workdir_completion(&mut self, host: &HostId, current: &str, matches: Vec<String>) {
        if !matches!(self.picker.as_ref(), Some(active) if matches!(&active.kind, PickerKind::Workdir { host: h, .. } if h == host) && active.picker.input.text() == current)
        {
            return;
        }
        if matches.is_empty() {
            return;
        }
        self.picker.as_mut().unwrap().picker.set_text(&matches[0]);
        self.workdir_completion = Some(WorkdirCompletion { matches, index: 0 });
        self.sync_workdir_picker_list();
    }

    /// A path as it should read on screen.
    ///
    /// Almost a no-op now: every path the dashboard holds arrived in the
    /// host-canonical `~` form (§3), because the backend that produced it
    /// collapsed it. The one remaining job is a *local absolute* path that never
    /// crossed the seam — a `ResumeCandidate.cwd` read straight off disk, say —
    /// which is still worth abbreviating against our own home. A `~` form passes
    /// straight through (`collapse_home` is idempotent and leaves it alone), so
    /// this can't mangle another host's path with our home.
    pub(super) fn shorten_path<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        cm_core::paths::collapse_home(path, &self.home_dir).into()
    }

    /// The emoji shown for a host in the table's icon column and the host
    /// pickers: the configured one, else a deterministic emoji derived from the
    /// label — so a host always reads as an icon (§9) without the user having
    /// configured anything, and the same host keeps the same glyph run to run.
    pub(super) fn host_icon(&self, host: &HostId) -> String {
        if let Some(icon) = self.host_icons.get(host) {
            return icon.clone();
        }
        // This machine is the one host the user never chose a name for, so it
        // gets a fixed glyph rather than a hash of an arbitrary hostname.
        if self.backends.first().is_some_and(|b| &b.host_id() == host) {
            return "🏠".to_string();
        }
        // Each glyph that has a text presentation carries an explicit variation
        // selector (`U+FE0F`), for the same reason the header's ☁️ tally does:
        // bare `U+1F5A5` / `U+1F6F0` / `U+2699` render as hairline monochrome
        // outlines in the row's foreground colour, and this icon is now the row's
        // *only* host marker (the Host column's name and the per-host colour both
        // went away), so one that washes out leaves the row saying nothing about
        // where it lives. The selector also makes `unicode-width` agree with the
        // two cells the terminal paints, which is what the icon column pads to.
        const FALLBACK: [&str; 8] = [
            "🖥\u{FE0F}",
            "🛰\u{FE0F}",
            "🐧",
            "📦",
            "⚙\u{FE0F}",
            "🌐",
            "🔷",
            "🧊",
        ];
        FALLBACK[format::stable_index(&host.0, FALLBACK.len())].to_string()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests;
