//! The dashboard's process lifecycle and its event loop.
//!
//! [`run`] owns the terminal (raw mode, alt screen, the keyboard-enhancement
//! and mouse modes) and the single-instance check; [`run_app`] is the loop
//! inside it. Each pass consumes input and completed background operations,
//! applies backend changes, and advances redraw and notification timers.
//!
//! **This is where an [`Action`] becomes a side effect.** `keys.rs` decides
//! *what* the user asked for and returns a description; the free functions here
//! (`start_new_session`, `attach_pool_session`, `start_kill`, `advance_restart`, …) are
//! what actually spawn a window, reach a host, or move a session. Anything that
//! can wait on a host or terminal runs in an owned background operation.
//! `block_in_place` would still suspend this loop and prevent repainting.
//!
//! Almost every constant in this file is a **floor or a debounce**, and each
//! exists because something below it is expensive or flappy — a `snapshot()` of
//! the window tree, a preview capture, a reload of every state file. Their docs
//! carry the measurement; changing one without reading it is how the dashboard
//! gets slow.

use anyhow::{Context, Result, bail};
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyboardEnhancementFlags, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use std::time::{Duration, Instant};

use super::notifications::Level;
use super::render_backend::DashboardTerminal;
use crate::agent::AgentKind;
use crate::backend::{
    AttachPlan, Backend, CleanupPolicy, KillOutcome, OpenSpec, ResumePlan, ShellPlan,
};
use crate::config;
use crate::state::{self, HostId, SessionKey};
use crate::terminal::{
    self, Capabilities, SessionsLayout, SpawnCommand, SpawnSpec, SpawnTarget, Tab, WindowId,
};

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    Action, App, InputMode, KillOrigin, KillResult, KillWindow, PickerKind, ReportOrigin,
    RestartSpec, ResumeLoad, SessionSnapshotEntry,
};
use crate::backend::vcs::Prepared;

/// Lines of terminal output captured for the preview panel — its vertical
/// scroll-up depth. The draw side (`draw_preview`) parses/scrolls within this.
const PREVIEW_CAPTURE_LINES: usize = 2000;

/// Floor between *backstop* detach-prune terminal snapshots.
///
/// Detachment is event-driven now: the attach window reports its own end
/// (`report_on_exit_argv` → `state::DetachReport`), which covers a closed
/// window, an in-session shpool detach and a dropped ssh alike. What no trap can
/// cover is the terminal emulator dying outright, so this heartbeat stays as the
/// thing that eventually notices — and, being a backstop rather than the primary
/// path, it can be slow. Which matters, because on zellij a `snapshot()` is
/// `list-panes` (~20ms/pane, ~475ms at 22 panes) awaited inline in the loop.
///
/// A tab-cache refresh that needs the snapshot anyway may still prune off the
/// same data, so the throttle never starves the tab cache (see the reload loop's
/// snapshot gate), and real evidence short-circuits it entirely
/// ([`arm_detach_prune`]).
const DETACH_PRUNE_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// Floor on *evidence-driven* detach prunes — the ones armed by something that
/// suggests a bound window just died (the dashboard regaining focus after the
/// user closed one, a preview capture that no longer answers) rather than by the
/// steady `DETACH_PRUNE_MIN_INTERVAL` heartbeat.
///
/// Much shorter than the heartbeat because it fires on a real signal, not on a
/// clock — but not zero: focus events flap (a window manager can emit several as
/// the user tabs through), and each prune is a `snapshot()`, which on zellij is
/// the ~20ms-per-pane `list-panes`.
const EVIDENCE_PRUNE_MIN_INTERVAL: Duration = Duration::from_secs(2);

// =============================================================================
// The run loop's own state
// =============================================================================

/// The three background channels the loop owns, and the request generation that
/// guards one of them.
///
/// These lived on `App` only because `App::new` was a convenient place to build
/// a channel — nothing outside this file ever touched them. Held here instead,
/// they are the loop's state in the loop's scope, and a fourth channel is one
/// field rather than one more thing `App` carries for a reader to rule out.
///
/// Each `tx` is cloned into the task that will answer; each `rx` is drained by
/// [`drain_background_results`].
struct LoopInboxes {
    /// Resumable lists arriving from a background fetch, and the sequence number
    /// that tells a live one from a stale one.
    ///
    /// A remote `ListResumable` is a blocking round trip over ssh; running it on
    /// the UI thread froze the dashboard for its whole duration, which is what
    /// made `Ctrl-h` in the resume picker feel broken. The picker now opens
    /// empty and interactive, and the list lands here when it lands. `seq` is
    /// bumped per request, so a user who switches hosts twice in a second gets
    /// the *second* answer, not whichever host replied last.
    resume_rx: tokio::sync::mpsc::UnboundedReceiver<ResumeLoad>,
    resume_tx: tokio::sync::mpsc::UnboundedSender<ResumeLoad>,
    recovery_notices: std::collections::HashMap<HostId, super::notifications::NotificationId>,
    resume_seq: u64,
    resume_notice: Option<super::notifications::NotificationId>,
    upgrade_rx: tokio::sync::mpsc::UnboundedReceiver<super::UpgradeReport>,
    upgrade_tx: tokio::sync::mpsc::UnboundedSender<super::UpgradeReport>,
    /// Kills coming back from the round trip that carried them, for the same
    /// reason the resume list does: a remote `KillSession` is an ssh round trip,
    /// and running it on the UI thread meant `X` froze the dashboard until the
    /// host answered — the whole span in which the row it killed sat there
    /// looking alive. The row now goes at the keystroke
    /// (`Backend::presume_killed`) and the answer lands here, where it is either
    /// nothing to do or grounds to put the row back.
    ///
    /// No sequence number, unlike `resume_rx`: each result names the session it
    /// belongs to, so two kills in flight can't be confused for one another.
    kill_rx: tokio::sync::mpsc::UnboundedReceiver<KillResult>,
    kill_tx: tokio::sync::mpsc::UnboundedSender<KillResult>,
    vcs_rx: tokio::sync::mpsc::UnboundedReceiver<VcsMsg>,
    vcs_tx: tokio::sync::mpsc::UnboundedSender<VcsMsg>,
    restarts: super::restart::Restarts,
}

enum VcsMsg {
    PushPrepared {
        host: HostId,
        cwd: String,
        result: Result<Prepared<cm_core::vcs::PreparedVcsPush>, String>,
    },
    PullPrepared {
        host: HostId,
        cwd: String,
        result: Result<Prepared<cm_core::vcs::PreparedVcsPull>, String>,
    },
    Status {
        host: HostId,
        cwd: String,
        snapshot: Option<cm_core::vcs::VcsSnapshot>,
    },
    Command {
        host: HostId,
        cwd: String,
        ok: bool,
        message: String,
    },
}

impl LoopInboxes {
    fn new() -> Self {
        let (resume_tx, resume_rx) = tokio::sync::mpsc::unbounded_channel();
        let (upgrade_tx, upgrade_rx) = tokio::sync::mpsc::unbounded_channel();
        let (kill_tx, kill_rx) = tokio::sync::mpsc::unbounded_channel();
        let (vcs_tx, vcs_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            resume_rx,
            resume_tx,
            recovery_notices: Default::default(),
            resume_seq: 0,
            resume_notice: None,
            upgrade_rx,
            upgrade_tx,
            kill_rx,
            kill_tx,
            vcs_rx,
            vcs_tx,
            restarts: Default::default(),
        }
    }
}

/// Whether the detach prune's floor (`DETACH_PRUNE_MIN_INTERVAL`) has elapsed
/// since its last snapshot. `None` (never pruned) is always due. Pure so the
/// throttle is unit-tested without a wall clock.
fn detach_prune_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= DETACH_PRUNE_MIN_INTERVAL)
}

const VCS_DETAIL_POLL: Duration = Duration::from_secs(15);
const VCS_RPC_TIMEOUT: Duration = Duration::from_secs(40);
const VCS_COMMAND_TIMEOUT: Duration = Duration::from_secs(70);

enum RemoteReach {
    Local,
    Down,
    Up(std::sync::Arc<crate::backend::RemoteBackend>),
}

fn remote_reach(app: &App, host: &HostId) -> RemoteReach {
    match app.backend_for(host) {
        Some(Backend::Local(_)) => RemoteReach::Local,
        None => RemoteReach::Down,
        Some(backend) if !backend.conn_state().is_connected() => RemoteReach::Down,
        Some(Backend::Remote(backend)) => RemoteReach::Up(std::sync::Arc::clone(backend)),
    }
}

async fn read_vcs(
    remote: RemoteReach,
    cwd: String,
    refresh_remote: bool,
) -> Option<cm_core::vcs::VcsSnapshot> {
    let deadline = Instant::now() + cm_core::vcs::STATUS_LIMIT;
    match remote {
        RemoteReach::Down => None,
        RemoteReach::Up(remote) => {
            remote
                .vcs_status_within(VCS_RPC_TIMEOUT, cwd, refresh_remote)
                .await
        }
        RemoteReach::Local => Some(
            tokio::task::spawn_blocking(move || {
                cm_core::vcs::dashboard_status(&cwd, refresh_remote, None, deadline)
            })
            .await
            .unwrap_or_default(),
        ),
    }
}

fn prepare_vcs_command(
    app: &mut App,
    tx: &tokio::sync::mpsc::UnboundedSender<VcsMsg>,
    host: HostId,
    cwd: String,
    push: bool,
) {
    let key = (host.clone(), cwd.clone());
    if app.vcs_commands.contains_key(&key) {
        app.notify(
            Level::Warning,
            vcs_notice(&host, &cwd, "A Git operation is already running"),
        );
        return;
    }
    let verb = if push {
        "Preparing push…"
    } else {
        "Preparing pull…"
    };
    let id = app.notify(Level::Progress, vcs_notice(&host, &cwd, verb));
    app.notifications
        .set_progress_title(id, if push { "pushing" } else { "pulling" });
    app.vcs_commands.insert(key, id);
    let remote = remote_reach(app, &host);
    let tx = tx.clone();
    let deadline = Instant::now() + cm_core::vcs::COMMAND_LIMIT;
    tokio::spawn(async move {
        let msg = if push {
            let result = match remote {
                RemoteReach::Down => Err("disconnected".into()),
                RemoteReach::Local => {
                    let work_cwd = cwd.clone();
                    tokio::task::spawn_blocking(move || {
                        cm_core::vcs::prepare_push(&work_cwd, deadline)
                    })
                    .await
                    .unwrap_or_else(|_| Err("git failed".into()))
                    .map(|p| Prepared::Legacy(Box::new(p)))
                }
                RemoteReach::Up(remote) => {
                    remote
                        .prepare_push_within(VCS_COMMAND_TIMEOUT, cwd.clone())
                        .await
                }
            };
            VcsMsg::PushPrepared { host, cwd, result }
        } else {
            let result = match remote {
                RemoteReach::Down => Err("disconnected".into()),
                RemoteReach::Local => {
                    let work_cwd = cwd.clone();
                    tokio::task::spawn_blocking(move || {
                        cm_core::vcs::prepare_pull(&work_cwd, deadline)
                    })
                    .await
                    .unwrap_or_else(|_| Err("git failed".into()))
                    .map(|p| Prepared::Legacy(Box::new(p)))
                }
                RemoteReach::Up(remote) => {
                    remote
                        .prepare_pull_within(VCS_COMMAND_TIMEOUT, cwd.clone())
                        .await
                }
            };
            VcsMsg::PullPrepared { host, cwd, result }
        };
        let _ = tx.send(msg);
    });
}

/// Ask for the selected checkout's status while the detail panel can show it.
/// Returns immediately; the answer arrives on `tx`. Git never runs here.
fn poll_vcs(app: &mut App, tx: &tokio::sync::mpsc::UnboundedSender<VcsMsg>) {
    if !app.detail_visible {
        return;
    }
    let Some(session) = app.selected_session() else {
        return;
    };
    if app.session_reconnecting(&session) {
        return;
    }
    let host = session.host.clone();
    let cwd = session.cwd.clone();
    let interval = VCS_DETAIL_POLL;
    let refresh_remote;
    {
        let slot = app.vcs.entry((host.clone(), cwd.clone())).or_default();
        if slot.inflight {
            return;
        }
        if slot.asked.is_some_and(|asked| asked.elapsed() < interval) {
            return;
        }
        slot.asked = Some(Instant::now());
        // Client and host cooldowns start at different instants. Retry an
        // expired successful check on the next poll rather than waiting a
        // second whole minute when the host just missed its cooldown.
        let stale = matches!(&slot.view, super::VcsView::Snapshot(snapshot)
            if snapshot.remote_check.label() == Some("stale"));
        refresh_remote = stale
            || slot
                .remote_asked
                .is_none_or(|asked| asked.elapsed() >= cm_core::vcs::REMOTE_REFRESH_INTERVAL);
        if refresh_remote {
            slot.remote_asked = Some(Instant::now());
        }
        slot.inflight = true;
    }
    let remote = match remote_reach(app, &host) {
        RemoteReach::Up(backend) => RemoteReach::Up(backend),
        RemoteReach::Down => {
            if let Some(slot) = app.vcs.get_mut(&(host, cwd)) {
                slot.view = super::VcsView::Unavailable;
                slot.inflight = false;
            }
            return;
        }
        RemoteReach::Local => RemoteReach::Local,
    };
    let report_cwd = cwd.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let snapshot = read_vcs(remote, cwd, refresh_remote).await;
        let _ = tx.send(VcsMsg::Status {
            host,
            cwd: report_cwd,
            snapshot,
        });
    });
}

fn vcs_notice(host: &HostId, cwd: &str, message: &str) -> String {
    format!("{message}\n{}: {cwd}", host.0)
}

fn finish_vcs_command(app: &mut App, host: HostId, cwd: String, ok: bool, message: String) {
    let key = (host.clone(), cwd.clone());
    if let Some(slot) = app.vcs.get_mut(&key) {
        slot.asked = None;
        slot.remote_asked = None;
        slot.inflight = false;
    }
    let level = if ok { Level::Success } else { Level::Error };
    let message = vcs_notice(&host, &cwd, &message);
    if let Some(id) = app.vcs_commands.remove(&key) {
        app.update_notification(id, level, message);
    }
}

/// Up to date with the remote: run without a review. A Tower that does not
/// list commits always gets one.
fn nothing_to_push(plan: &Prepared<cm_core::vcs::PreparedVcsPush>) -> bool {
    match plan {
        Prepared::Legacy(p) => p.outgoing_commits().is_empty(),
        Prepared::Tower(p) => p.outgoing.as_ref().is_some_and(|o| o.total == 0),
    }
}

fn apply_vcs(app: &mut App, tx: &tokio::sync::mpsc::UnboundedSender<VcsMsg>, msg: VcsMsg) {
    match msg {
        VcsMsg::PushPrepared { host, cwd, result } => {
            // Navigation must not retarget the prepared command. Reviews wait
            // for an idle UI and retain the checkout captured at the keystroke.
            let Some(&id) = app.vcs_commands.get(&(host.clone(), cwd.clone())) else {
                return;
            };
            match result {
                Ok(plan) if !nothing_to_push(&plan) => {
                    app.update_notification(
                        id,
                        Level::Info,
                        vcs_notice(&host, &cwd, "Push awaiting confirmation"),
                    );
                    app.vcs_pushes
                        .push_back(super::vcs_confirm::PushConfirmation { host, cwd, plan });
                    app.show_vcs_confirmation();
                }
                Ok(plan) => start_vcs_push(app, tx, host, cwd, plan),
                Err(error) => finish_vcs_command(app, host, cwd, false, error),
            }
        }
        VcsMsg::PullPrepared { host, cwd, result } => {
            if !app.vcs_commands.contains_key(&(host.clone(), cwd.clone())) {
                return;
            }
            match result {
                Ok(plan) => start_vcs_pull(app, tx, host, cwd, plan),
                Err(error) => finish_vcs_command(app, host, cwd, false, error),
            }
        }
        VcsMsg::Status {
            host,
            cwd,
            snapshot,
        } => {
            let slot = app.vcs.entry((host, cwd)).or_default();
            slot.inflight = false;
            slot.view = match snapshot {
                Some(snapshot) => super::VcsView::Snapshot(snapshot),
                None => super::VcsView::Unavailable,
            };
        }
        VcsMsg::Command {
            host,
            cwd,
            ok,
            message,
        } => {
            finish_vcs_command(app, host, cwd, ok, message);
        }
    }
}

fn start_vcs_push(
    app: &mut App,
    tx: &tokio::sync::mpsc::UnboundedSender<VcsMsg>,
    host: HostId,
    cwd: String,
    plan: Prepared<cm_core::vcs::PreparedVcsPush>,
) {
    let summary = match &plan {
        Prepared::Legacy(p) => format!("Pushing {} ↔ {}…", p.branch(), p.destination()),
        Prepared::Tower(p) => format!("Pushing {} ↔ {}…", p.branch, p.destination),
    };
    start_vcs_command(
        app,
        tx,
        host,
        cwd,
        "pushing",
        summary,
        |remote, cwd, deadline| async move {
            match (remote, plan) {
                (Some(remote), Prepared::Tower(p)) => {
                    remote.execute_tower_vcs(VCS_COMMAND_TIMEOUT, p).await
                }
                (Some(remote), Prepared::Legacy(p)) if remote.ssh_tower().is_none() => {
                    remote
                        .execute_push_within(VCS_COMMAND_TIMEOUT, cwd, p)
                        .await
                }
                (None, Prepared::Legacy(p)) => tokio::task::spawn_blocking(move || {
                    cm_core::vcs::execute_push(&cwd, &p, deadline)
                })
                .await
                .unwrap_or_else(|_| Err("git failed".into())),
                _ => Err("Host backend changed; prepare the operation again".into()),
            }
        },
    );
}

fn start_vcs_pull(
    app: &mut App,
    tx: &tokio::sync::mpsc::UnboundedSender<VcsMsg>,
    host: HostId,
    cwd: String,
    plan: Prepared<cm_core::vcs::PreparedVcsPull>,
) {
    let summary = match &plan {
        Prepared::Legacy(p) => format!("Pulling {} ↔ {}…", p.branch(), p.destination()),
        Prepared::Tower(p) => format!("Pulling {} ↔ {}…", p.branch, p.destination),
    };
    start_vcs_command(
        app,
        tx,
        host,
        cwd,
        "pulling",
        summary,
        |remote, cwd, deadline| async move {
            match (remote, plan) {
                (Some(remote), Prepared::Tower(p)) => {
                    remote.execute_tower_vcs(VCS_COMMAND_TIMEOUT, p).await
                }
                (Some(remote), Prepared::Legacy(p)) if remote.ssh_tower().is_none() => {
                    remote
                        .execute_pull_within(VCS_COMMAND_TIMEOUT, cwd, p)
                        .await
                }
                (None, Prepared::Legacy(p)) => tokio::task::spawn_blocking(move || {
                    cm_core::vcs::execute_pull(&cwd, &p, deadline)
                })
                .await
                .unwrap_or_else(|_| Err("git failed".into())),
                _ => Err("Host backend changed; prepare the operation again".into()),
            }
        },
    );
}

fn start_vcs_command<Fut>(
    app: &mut App,
    tx: &tokio::sync::mpsc::UnboundedSender<VcsMsg>,
    host: HostId,
    cwd: String,
    title: &'static str,
    summary: String,
    run: impl FnOnce(Option<std::sync::Arc<crate::backend::RemoteBackend>>, String, Instant) -> Fut
    + Send
    + 'static,
) where
    Fut: std::future::Future<Output = Result<String, String>> + Send + 'static,
{
    let remote = match remote_reach(app, &host) {
        RemoteReach::Up(backend) => Some(backend),
        RemoteReach::Down => {
            finish_vcs_command(app, host, cwd, false, "disconnected".into());
            return;
        }
        RemoteReach::Local => None,
    };
    let id = app.vcs_commands[&(host.clone(), cwd.clone())];
    app.update_notification(id, Level::Progress, vcs_notice(&host, &cwd, &summary));
    app.notifications.set_progress_title(id, title);
    let report_cwd = cwd.clone();
    let tx = tx.clone();
    let deadline = Instant::now() + cm_core::vcs::COMMAND_LIMIT;
    tokio::spawn(async move {
        let (ok, message) = match run(remote, cwd, deadline).await {
            Ok(message) => (true, message),
            Err(message) => (false, message),
        };
        let _ = tx.send(VcsMsg::Command {
            host,
            cwd: report_cwd,
            ok,
            message,
        });
    });
}

/// Arm the detach prune for the *next* loop iteration, given evidence that a
/// bound window may be gone (see [`EVIDENCE_PRUNE_MIN_INTERVAL`]).
///
/// Clearing `last_detach_prune` is what makes [`detach_prune_due`] fire
/// immediately; the short floor keeps a burst of evidence (focus flapping, a
/// preview retry storm) from turning into a burst of snapshots. Deliberately
/// *arming* rather than pruning on the spot: a failed rc call or an unreadable
/// window is not proof the window is gone, and only a real snapshot may retire a
/// binding (see [`prune_detached_from_tabs`]).
fn arm_detach_prune(last_detach_prune: &mut Option<Instant>, now: Instant) {
    if last_detach_prune.is_none_or(|t| now.duration_since(t) >= EVIDENCE_PRUNE_MIN_INTERVAL) {
        *last_detach_prune = None;
    }
}

/// Watch the sessions dir for detach reports, flipping `dirty` on any change.
///
/// A watcher of its own rather than a ride on the local backend's: under pooled
/// localhost `backends[0]` is a socket client with no filesystem watcher at all,
/// and the reports are written here regardless. It is also *not* routed through
/// `fs_dirty` — retiring a binding needs no session re-read, so making it wait
/// out the reload debounce would only delay the one thing this exists to make
/// immediate. Best-effort: `None` falls back to draining the reports on the
/// reload tick (like the bell sentinels), with the periodic prune as the
/// backstop for the detection itself.
fn start_detach_report_watcher(dirty: Arc<AtomicBool>) -> Option<notify::RecommendedWatcher> {
    use notify::Watcher as _;
    let sink = dirty.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        // Access events (our own reads, including the drain's) would otherwise
        // wake us in a loop.
        if res.is_ok_and(|e| !matches!(e.kind, notify::EventKind::Access(_))) {
            sink.store(true, Ordering::Relaxed);
        }
    })
    .ok()?;
    let dir = state::sessions_dir();
    if let Err(e) = watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
        tracing::warn!("could not watch {} for detach reports: {e}", dir.display());
        return None;
    }
    Some(watcher)
}

/// Drop every binding whose window is missing from `tabs`, and persist what's
/// left. Returns whether anything was dropped.
///
/// Two properties this exists to hold, both easy to get wrong at a call site:
///
/// * **It takes a real snapshot, never an absent one.** A failed `snapshot()`
///   is not "no windows are alive" — feeding an empty live-set to
///   `prune_detached_sessions` drops *every* binding, so one transient
///   `kitten @ ls` / `list-panes` error would strand every session as detached
///   (and, for a pooled one, arm auto-reattach to respawn a window it already
///   has). Callers must only reach here with a snapshot that succeeded.
/// * **The prune reaches `window-bindings.json`.** That file is what the
///   external `focus` bell resolves against and what the next startup re-seeds
///   from, and `reload_sessions` — its only other writer — may not run for a
///   long while: closing an attach window changes nothing the dashboard
///   watches, which is the whole reason the timer prune below exists.
pub(super) fn prune_detached_from_tabs(app: &mut App, tabs: &[Tab]) -> bool {
    let live: HashSet<WindowId> = tabs.iter().flat_map(|t| &t.windows).cloned().collect();
    let dropped = !app.prune_detached_sessions(&live).is_empty();
    if dropped {
        app.write_window_bindings_file();
    }
    dropped
}

/// Open (or re-scope) the resume picker on `host` **immediately**, then fetch
/// its list without blocking the UI.
///
/// Scoped to a single host on purpose (§9): the cross-host union this replaced
/// made the resume picker's scope implicit and its cost proportional to the
/// number of configured hosts. `Ctrl-h` inside the picker switches host, and the
/// title says which one you're looking at.
///
/// The fetch used to run inline on a `block_in_place`, which for a remote host
/// is an ssh round trip — pressing `r`, or `Ctrl-h` onto a remote, froze every
/// frame until it answered. Now the popup appears first, marked loading, and
/// [`apply_resume_load`] fills it in when the reply arrives. Both local and
/// remote inventories run off-thread; cached rows remain usable meanwhile.
fn start_resume_load(app: &mut App, inboxes: &mut LoopInboxes, host: HostId, reseed: bool) {
    let limit = config::get().launcher.resume_list_limit;
    if let Some(id) = inboxes.resume_notice.take() {
        app.notifications.remove(id);
    }
    inboxes.resume_notice =
        Some(app.notify(Level::Progress, format!("Loading sessions…\n{}", host.0)));
    inboxes.resume_seq += 1;
    let seq = inboxes.resume_seq;
    let mut cached = app.resume_cache.get(&host).cloned().unwrap_or_default();
    if matches!(app.backend_for(&host), Some(Backend::Remote(remote)) if remote.tower_enabled()) {
        // The host may have changed Tower's endpoint since the last picker.
        cached.retain(|row| row.agent != AgentKind::Codex);
    }
    if reseed {
        app.reseed_resume_picker(host.clone(), cached);
    } else {
        app.open_resume_picker(host.clone(), cached);
    }
    app.set_picker_loading(true);
    // One shape for the reply whichever arm answers, so the seq/reseed/host
    // bookkeeping can't drift between the inline paths and the spawned one.
    let load = move |host: HostId, (candidates, errors), cached, source| ResumeLoad {
        seq,
        reseed,
        host,
        candidates,
        errors,
        cached,
        source,
    };
    match app.backend_for(&host) {
        None => {
            let errors = vec![format!("unknown host {}", host.0)];
            let reply = load(host, (Vec::new(), errors), false, None);
            apply_resume_load(app, inboxes, reply);
        }
        // Remote: hand the blocking round trip to a pool thread. The `Arc` clone
        // is why `Backend::Remote` holds one — a spawned task can't borrow the
        // `App` that owns the backend.
        Some(Backend::Remote(remote)) => {
            let remote = std::sync::Arc::clone(remote);
            let source = Some(super::ResumeSource::Remote(std::sync::Arc::downgrade(
                &remote,
            )));
            let tx = inboxes.resume_tx.clone();
            if let Some(tower) = remote.ssh_tower().cloned() {
                tokio::spawn(async move {
                    let rows = tower.resume_candidates(limit).await;
                    let _ = tx.send(load(host, rows, false, source));
                });
                return;
            }
            tokio::task::spawn_blocking(move || {
                let (candidates, errors, cached) =
                    remote.list_resumable_snapshot(limit, true, true);
                let _ = tx.send(load(
                    host.clone(),
                    (candidates, errors),
                    cached,
                    source.clone(),
                ));
                // An old server ignored cached_only and already answered fresh.
                if cached {
                    let (candidates, errors, _) =
                        remote.list_resumable_snapshot(limit, false, true);
                    let _ = tx.send(load(host, (candidates, errors), false, source));
                }
            });
        }
        Some(backend) => {
            let inventory = backend.resume_inventory().expect("local inventory");
            let source = Some(super::ResumeSource::Local(std::sync::Arc::downgrade(
                &inventory,
            )));
            let home = app.home_dir.clone();
            let tx = inboxes.resume_tx.clone();
            tokio::task::spawn_blocking(move || {
                let mut result = inventory.refresh(limit, true);
                for candidate in &mut result.candidates {
                    candidate.cwd = cm_core::paths::collapse_home(&candidate.cwd, &home);
                }
                let _ = tx.send(load(
                    host,
                    (result.candidates, result.errors),
                    false,
                    source,
                ));
            });
        }
    }
}

/// Begin a host's server upgrade: snapshot what it will cost, take the host off
/// the air, and hand the ssh to a background task.
///
/// The order is the safety property, and it is the same one the remote script
/// keeps. Here it is about *this* side: the restore list has to be taken before
/// the suspend, because dropping the backend clears the mirror those rows live
/// in, and once they are gone there is no record of what the restart ended.
///
/// The gate is re-checked rather than trusted from the keystroke — a session can
/// go from idle to working while the confirm sits on screen, and that is exactly
/// the session this must not take down.
fn start_host_upgrade(app: &mut App, inboxes: &LoopInboxes, host: HostId) {
    if app.operations.contains(&format!("upgrade:{}", host.0)) {
        return;
    }
    if !app.operations.has_capacity() {
        app.notify(
            Level::Warning,
            "Too many operations running; try upgrading again shortly".into(),
        );
        return;
    }
    let Some(offer) = app
        .backend_for(&host)
        .and_then(crate::backend::Backend::upgrade_offer)
    else {
        app.set_status(format!("{} has nothing to upgrade to", host.0), true);
        return;
    };
    if let Some(why) = app.upgrade_blocker(&host) {
        app.set_status(format!("Cannot upgrade {}: {why}", host.0), true);
        return;
    }
    // Only an ssh host can be upgraded: the probe that minted this offer runs
    // over ssh, so a socket-transport host never has one — but read the config
    // rather than assume it, since that is where the target actually lives.
    let Some(config) = super::hosts::load_hosts()
        .into_iter()
        .find(|h| h.label == host.0)
    else {
        app.set_status(format!("{} is no longer configured", host.0), true);
        return;
    };
    let Some(target) = config.ssh else {
        app.set_status(
            format!(
                "{} is reached over a socket — upgrade its server there",
                host.0
            ),
            true,
        );
        return;
    };

    let restores = app.upgrade_restore_list(&host);
    let n = restores.len();
    app.upgrade_restores.insert(host.clone(), restores);
    app.suspend_for_upgrade(&host);

    let tx = inboxes.upgrade_tx.clone();
    let options = config.options.clone();
    let reported = host.clone();
    let version = offer.version.clone();
    app.start_operation(
        format!("upgrade:{}", host.0),
        format!("Upgrading {} to {version}…", host.0),
        None,
        async move {
            let error = crate::backend::upgrade_host_server(&target, &options, &offer)
                .await
                .err();
            let _ = tx.send(super::UpgradeReport {
                host: reported,
                error,
            });
            Ok(())
        },
        |_, ()| {},
    );
    app.set_status(
        match n {
            0 => format!("Upgrading {} to {version}\u{2026}", host.0),
            n => format!(
                "Upgrading {} to {version} — {n} {} will be resumed",
                host.0,
                super::plural_sessions(n)
            ),
        },
        false,
    );
}

/// Put a host back on the air after its upgrade attempt, and decide what became
/// of the sessions it owed.
///
/// **A failure drops the restore list**, and that is a deliberate trade rather
/// than an oversight. The remote script runs under `set -e` with everything
/// destructive downstream of the host's own `self-check`, so the overwhelmingly
/// common failure — a payload the host refuses, a transfer that broke — stopped
/// nothing and killed nothing, and resuming those sessions would fork every one
/// of them into a live duplicate. The residual case, a stop that succeeded
/// followed by a `mv` that didn't, does lose the automatic restore; it is named
/// in the message, and the sessions are still in the resume picker, because a
/// killed pool session leaves its transcript on the host untouched.
fn finish_host_upgrade(app: &mut App, report: super::UpgradeReport) {
    let host = report.host;
    match report.error {
        None => app.set_status(format!("{} upgraded — reconnecting…", host.0), false),
        Some(e) => {
            let owed = app.upgrade_restores.remove(&host).unwrap_or_default();
            let tail = match owed.len() {
                0 => String::new(),
                n => format!(
                    " ({n} {} left as-is; `r` resumes any the restart did end)",
                    super::plural_sessions(n)
                ),
            };
            app.set_status(format!("Could not upgrade {}: {e}{tail}", host.0), true);
        }
    }
    app.resume_after_upgrade(&host);
}

/// Fill the open resume picker in from a completed fetch, or say why it's empty.
///
/// A stale reply (the user has since switched hosts) is dropped, as is one that
/// arrives after the picker closed. An empty answer is reported per
/// [`ResumeLoad::reseed`]: a fresh `r` closes the popup and puts the reason on
/// the status line — the pre-async behaviour, and there is nothing in an empty
/// popup to act on — while a failed `Ctrl-h` switch keeps it open on the error
/// so the next host is one keystroke away. An open agent/host selector also
/// keeps its parent picker alive, allowing a different host to be chosen.
fn apply_resume_load(app: &mut App, inboxes: &LoopInboxes, load: ResumeLoad) {
    if load.seq != inboxes.resume_seq {
        return;
    }
    if !load.cached
        && let Some(id) = inboxes.resume_notice
    {
        if load.errors.is_empty() {
            app.notifications.remove(id);
        } else {
            app.update_notification(
                id,
                Level::Error,
                format!(
                    "Could not load sessions on {}: {}",
                    load.host.0,
                    load.errors.join("; ")
                ),
            );
        }
    }
    if !matches!(
        app.picker.as_ref().map(|a| &a.kind),
        Some(PickerKind::Resume { host, .. }) if *host == load.host
    ) {
        return;
    }
    let same_source = match (&load.source, app.backend_for(&load.host)) {
        (None, _) => true,
        (Some(super::ResumeSource::Remote(source)), Some(Backend::Remote(current))) => source
            .upgrade()
            .is_some_and(|source| std::sync::Arc::ptr_eq(&source, current)),
        (Some(super::ResumeSource::Local(source)), Some(current)) => source
            .upgrade()
            .zip(current.resume_inventory())
            .is_some_and(|(source, current)| std::sync::Arc::ptr_eq(&source, &current)),
        _ => false,
    };
    if !same_source {
        app.resume_cache.remove(&load.host);
        app.launch_options = None;
        app.reseed_resume_picker(load.host, Vec::new());
        app.set_picker_loading(false);
        if let Some(active) = app.picker.as_mut() {
            active
                .picker
                .set_error("Host connection changed; reopen the resume list");
        }
        return;
    }
    if load.cached && load.candidates.is_empty() {
        return; // A cache miss is followed by a refresh, not an empty inventory.
    }
    if !load.candidates.is_empty() || (!load.cached && load.errors.is_empty()) {
        app.resume_cache
            .insert(load.host.clone(), load.candidates.clone());
    }
    if !load.candidates.is_empty() {
        // The popup was interactive while the fetch ran (that's the point), so
        // anything in the filter is the user's. `reseed_resume_picker` clears it
        // — right for a `Ctrl-h` host switch, where the query was aimed at the
        // host you just left, but wrong for the list you were already waiting
        // for — so carry it back across.
        let selected = app.selected_resume();
        let active = app.picker.as_ref().unwrap();
        let input = active.picker.input.clone();
        let cursor = active.picker.cursor;
        app.reseed_resume_picker(load.host, load.candidates);
        if let Some(active) = app.picker.as_mut() {
            active.picker.input = input;
            if let PickerKind::Resume { candidates, .. } = &active.kind {
                let filtered = active.picker.filtered();
                active.picker.cursor = filtered
                    .iter()
                    .position(|index| {
                        selected.as_ref().is_some_and(|(_, selected)| {
                            candidates[*index].agent == selected.agent
                                && candidates[*index].session_id == selected.session_id
                        })
                    })
                    .unwrap_or_else(|| cursor.min(filtered.len().saturating_sub(1)));
            }
            if !load.cached && !load.errors.is_empty() {
                active
                    .picker
                    .set_error(format!("Refresh incomplete: {}", load.errors.join("; ")));
            }
        }
        app.set_picker_loading(load.cached);
        return;
    }
    let msg = if load.errors.is_empty() {
        if let Some(active) = app.picker.as_mut()
            && let PickerKind::Resume { candidates, .. } = &mut active.kind
        {
            candidates.clear();
            active.picker.items.clear();
            active.picker.cursor = 0;
        }
        format!("No resumable sessions on {}", load.host.0)
    } else {
        format!("List sessions failed: {}", load.errors.join("; "))
    };
    app.set_picker_loading(false);
    if !load.errors.is_empty()
        && app
            .picker
            .as_ref()
            .is_some_and(|active| !active.picker.items.is_empty())
    {
        app.picker
            .as_mut()
            .unwrap()
            .picker
            .set_error(format!("Keeping cached sessions. {msg}"));
        return;
    }
    if load.reseed || app.launch_options.is_some() {
        if let Some(active) = app.picker.as_mut() {
            active.picker.set_error(msg);
        }
        return;
    }
    app.picker = None;
    app.input_mode = InputMode::Normal;
    app.set_status(msg, true);
}

/// How long a signalled process gets to exit on its own before its window is
/// closed anyway. Long enough for an agent to finish flushing (a SIGTERM'd
/// session is normally gone in well under a second, and the launcher's own exit
/// follows immediately), short enough that a wedged one still leaves within a
/// couple of heartbeats rather than parking a window forever.
const WINDOW_EXIT_GRACE: Duration = Duration::from_secs(3);
const WINDOW_EXIT_POLL: Duration = Duration::from_millis(25);

/// Close a session's window once the process inside it has gone — in the
/// background, so a keystroke never waits on it.
///
/// The close used to fire the instant the signal was sent, which asks a terminal
/// to tear down a window whose process is still live. Two things come of that.
/// The launcher loses the chance to run its own exit path (it removes its state
/// file and tears down the per-session hooks `--settings` injected), and a
/// terminal that *checks* refuses to do it quietly: Ghostty raises its
/// close-confirmation dialog, switching to the doomed tab to ask — so ending a
/// session put a prompt on screen instead of taking a row off it.
///
/// Waiting turns the close into a fallback rather than the mechanism. Every
/// backend captain-miao drives runs a session's command directly with no hold,
/// so a window whose process exits closes *itself*; by the time this fires there
/// is usually nothing left to close and the id no longer resolves. That is why
/// the close still happens unconditionally afterwards: it costs an ignored error
/// in the ordinary case (surface ids never recycle, so it cannot hit anything
/// else) and it is the only thing that clears the window in the two cases that
/// matter — a process that ignored the signal, and a backend configured to hold
/// its windows open.
///
/// `pid` is `None` whenever there is no local pid to watch (a pooled session's
/// window runs an attach client, not the launcher — see
/// [`App::window_process_pid`]), and then this is exactly the old behaviour.
fn close_window_when_free(window_id: WindowId, pid: Option<u32>) {
    tokio::spawn(async move {
        if let Some(pid) = pid {
            let deadline = Instant::now() + WINDOW_EXIT_GRACE;
            while process_is_alive(pid) && Instant::now() < deadline {
                tokio::time::sleep(WINDOW_EXIT_POLL).await;
            }
        }
        if let Err(e) = terminal::get().close_window(&window_id).await {
            // Expected in the common case: the window closed with its process.
            tracing::debug!("close of {window_id:?} after its process exited: {e}");
        }
    });
}

/// Whether `pid` still names a live process. `kill(pid, 0)` reports delivery
/// permission without signalling, which is the cheapest liveness test there is —
/// and the only failure mode that matters here (the pid having been recycled
/// within the grace window) is one a `SIGTERM`'d launcher cannot produce fast
/// enough to be worth guarding.
fn process_is_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Ask `host` to end `key`, without making the user watch the round trip.
///
/// The row goes **now**: `presume_killed` hides it before the request is even
/// sent, and the blocking `KillSession` runs on a pool thread. That ordering is
/// the whole point — the kill is an ssh round trip, and it used to be made from
/// the UI thread, so the dashboard froze for its duration with the row it was
/// killing still on screen. Nothing is lost by guessing: the key names a session
/// on a host that is about to say the same thing, and [`apply_kill_result`] puts
/// the row back when the request fails or cleanup is rejected.
///
/// Returns whether a host was actually asked, so a batch can report an honest
/// count. Only an unknown `host` (a row whose host has since been removed from
/// the config — never a guess at `backends[0]`, §9) comes back false.
fn start_kill(
    app: &mut App,
    inboxes: &LoopInboxes,
    host: HostId,
    key: SessionKey,
    origin: KillOrigin,
    window: Option<(WindowId, Option<u32>)>,
) -> bool {
    if app.operations.contains(&format!("kill:{}:{key}", host.0)) {
        return false;
    }
    if !app.operations.has_capacity() {
        app.notify(
            Level::Warning,
            "Too many operations running; try closing this session again shortly".into(),
        );
        return false;
    }
    let Some(backend) = app.backend_for(&host) else {
        app.set_status(format!("Unknown host {}", host.0), true);
        return false;
    };
    let window = window.and_then(|(id, pid)| kill_window(app, &host, &key, id, pid));
    backend.presume_killed(&key);
    let task = backend.kill_session(key.clone(), CleanupPolicy::ForceIfUnavailable);
    let tx = inboxes.kill_tx.clone();
    let operation = format!("kill:{}:{key}", host.0);
    let description = if origin == KillOrigin::WindowClosed {
        String::new()
    } else {
        format!("Closing session…\n{}: {key}", host.0)
    };
    app.start_operation(
        operation,
        description,
        None,
        async move {
            let outcome = task.await.unwrap_or_else(|error| {
                KillOutcome::Failed(format!("Close session worker failed: {error}"))
            });
            let _ = tx.send(KillResult {
                host,
                key,
                outcome,
                origin,
                window,
            });
            Ok(())
        },
        |_, ()| {},
    );

    true
}

/// Settle a kill that has come back from its host: put the row back if the
/// request fails or cleanup is rejected, and report the result.
pub(super) fn apply_kill_result(app: &mut App, result: KillResult) {
    let KillResult {
        host,
        key,
        outcome,
        origin,
        window,
    } = result;
    if matches!(outcome, KillOutcome::Unreachable | KillOutcome::Failed(_)) {
        // Cleanup was not confirmed, so the launcher remains and hiding its
        // row was wrong. `AlreadyGone` is the opposite case and keeps the hide:
        // the host is telling us the session had ended before we asked.
        if let Some(backend) = app.backend_for(&host) {
            backend.unpresume_killed(&key);
        }
    }
    if matches!(
        outcome,
        KillOutcome::Signalled | KillOutcome::AlreadyGone | KillOutcome::Forced(_)
    ) && let Some(window) = window
    {
        finish_kill_window(app, &host, window);
    }
    if origin == KillOrigin::WindowClosed {
        // Silent by design — `close_reported_sessions` says why. A restored row
        // is the only feedback that path gives, and it needs no words.
        tracing::debug!("close-on-window-close: {host:?} {key} → {outcome:?}");
        return;
    }
    match outcome {
        KillOutcome::Signalled => {}
        // Not an error: the row leaving is what `X` was for, and it has.
        KillOutcome::AlreadyGone => app.set_status("Session had already ended".to_string(), false),
        KillOutcome::Forced(reason) => {
            use crate::backend::ForcedRemoval;
            let message = match reason {
                ForcedRemoval::AppServerUnreachable => {
                    "Session removed; Codex app-server unreachable. Server-side work may still be running."
                }
                ForcedRemoval::ThreadMissing => {
                    "Session removed; thread was not found on this Codex app-server."
                }
                ForcedRemoval::Unknown => "Session removed; server-side cleanup was not confirmed.",
            };
            app.set_status(message.to_string(), reason != ForcedRemoval::ThreadMissing);
        }
        KillOutcome::Failed(error) => {
            app.set_status(format!("Close session failed: {error}"), true)
        }
        KillOutcome::Unreachable => app.set_status(
            format!("Close session failed: {} did not answer", host.0),
            true,
        ),
    }
}

/// Capture the owner before sending cleanup. A pooled host can resume the same
/// session ID and a terminal can reuse its pane ID while the RPC is pending.
fn kill_window(
    app: &App,
    host: &HostId,
    key: &SessionKey,
    id: WindowId,
    pid: Option<u32>,
) -> Option<KillWindow> {
    let row = app
        .sessions
        .iter()
        .find(|row| &row.host == host && &row.key() == key)?;
    let token = row.binding_token();
    if let Some(token) = token
        && app.window_bindings.window_for(host, token) != Some(&id)
    {
        return None;
    }
    Some(KillWindow {
        id,
        pid,
        binding_token: token.map(str::to_owned),
        attach_id: token
            .and_then(|token| app.window_bindings.attach_id_for(host, token))
            .map(str::to_owned),
    })
}

fn finish_kill_window(app: &mut App, host: &HostId, window: KillWindow) {
    if let Some(token) = window.binding_token {
        if app.window_bindings.window_for(host, &token) != Some(&window.id)
            || app.window_bindings.attach_id_for(host, &token) != window.attach_id.as_deref()
        {
            return;
        }
        // Only retire the view just killed. An outstanding spawn can already
        // belong to a replacement with the same session token.
        app.window_bindings.remove(host, &token);
        app.mark_dirty(super::Cursor::FollowSession);
    }
    close_window_when_free(window.id, window.pid);
}

// =============================================================================
// Dashboard singleton
// =============================================================================

fn write_dashboard_pid_and_window() {
    let dir = state::state_dir();
    let _ = state::create_dir_all_private(&dir);
    let _ = std::fs::write(state::dashboard_pid_path(), std::process::id().to_string());
    if let Some(wid) = terminal::get().current_window() {
        // Prefix the dashboard's terminal-instance identity so the external
        // `focus` process only drives this window inside its own namespace
        // (Kitty window ids and zellij pane ids overlap).
        let identity = terminal::current_terminal_identity();
        let payload = state::format_dashboard_window_id(identity.as_deref(), &wid);
        let _ = std::fs::write(state::dashboard_window_id_path(), payload);
    }
}

/// Holds the dashboard's exclusive advisory lock for the whole process
/// lifetime. The `OwnedFd` must outlive `run()` — stored here so the kernel
/// keeps the `flock` held until the process exits (cleanly or via crash), at
/// which point it's auto-released. Dropping the fd would release the lock early.
static DASHBOARD_LOCK: std::sync::OnceLock<std::os::fd::OwnedFd> = std::sync::OnceLock::new();

/// Ensure this is the only dashboard by taking an exclusive advisory file lock
/// held for the process lifetime, instead of trusting the pid in
/// `dashboard.pid`. A bare pid check has a false-positive after a crash + OS
/// pid reuse: the stale file names a pid that now belongs to some unrelated
/// live process, so the launch wrongly bails "already running" and locks the
/// user out. `flock` has no such failure mode — the lock is released by the
/// kernel the instant the holding process dies, so a crash never strands it.
fn check_existing_dashboard() -> Result<()> {
    use std::os::fd::AsRawFd;
    // Lock a sibling file so the pid file stays a plain writable display value.
    let lock_path = state::dashboard_pid_path().with_extension("lock");
    let dir = state::state_dir();
    let _ = state::create_dir_all_private(&dir);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("Failed to open dashboard lock {}", lock_path.display()))?;
    let fd = std::os::fd::OwnedFd::from(file);
    // Non-blocking exclusive lock: EWOULDBLOCK/EAGAIN means another dashboard
    // holds it (genuinely running). Any other error is reported as-is.
    let rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        // EWOULDBLOCK (== EAGAIN on most platforms) means another dashboard
        // holds the lock — i.e. genuinely running. Compare values rather than
        // match patterns so the two equal-on-some-platforms constants don't
        // trip an unreachable-pattern lint.
        let code = err.raw_os_error();
        if code == Some(libc::EWOULDBLOCK) || code == Some(libc::EAGAIN) {
            bail!("Dashboard already running");
        }
        return Err(err).context("Failed to lock dashboard");
    }
    // Hold the fd for the process lifetime so the lock stays taken.
    let _ = DASHBOARD_LOCK.set(fd);
    Ok(())
}

fn cleanup_dashboard() {
    let _ = std::fs::remove_file(state::dashboard_pid_path());
    // The lock fd is auto-released on exit; remove the file too on clean exit.
    let _ = std::fs::remove_file(state::dashboard_pid_path().with_extension("lock"));
    let _ = std::fs::remove_file(state::dashboard_window_id_path());
    let _ = std::fs::remove_file(state::dashboard_sessions_snapshot_path());
}

/// Pop the previous run's session snapshot off disk. Returns the entries
/// whose launcher pid is no longer alive — those are the sessions the
/// previous dashboard knew about that died with it.
fn take_missing_from_snapshot(alive_pids: &HashSet<u32>, host: HostId) -> Vec<RestartSpec> {
    let path = state::dashboard_sessions_snapshot_path();
    let prior: Option<Vec<SessionSnapshotEntry>> = state::read_json(&path);
    // Even on a malformed file, drop it so we don't keep prompting.
    let _ = std::fs::remove_file(&path);
    let Some(prior) = prior else {
        return Vec::new();
    };
    prior
        .into_iter()
        .filter(|e: &SessionSnapshotEntry| !alive_pids.contains(&e.launcher_pid))
        .map(|e| RestartSpec {
            agent: e.agent,
            // Relaunch on this machine — the snapshot only ever holds
            // direct-local sessions (a pooled one survives a dashboard crash on
            // its own, so there is nothing to recover). The dead session's key
            // is carried only so the spec is well-formed; `kill_old: false`
            // means it is never used to signal anything.
            host: host.clone(),
            key: cm_core::state::SessionKey::from_launcher_pid(e.launcher_pid),
            window_id: Some(e.window_id),
            // Unread: `kill_old` is false below, so nothing is signalled and
            // there is no exit to wait for. The pid in the snapshot is the dead
            // launcher's anyway, and may since have been recycled.
            window_pid: None,
            cwd: e.cwd,
            session_id: e.session_id,
            flags: e.flags,
            // Crash recovery: the launcher_pid is already dead, so its child is
            // gone (and may be recycled) and window_id may collide with an
            // unrelated live window after a kitty relaunch. Never signal/close.
            kill_old: false,
        })
        .collect()
}

/// The dashboard's recorded window plus the terminal-instance identity it was
/// written in (`None` when the payload carries no identity). The `focus` command
/// compares that identity against its own before driving the window.
pub fn read_dashboard_window_id() -> Option<(Option<String>, WindowId)> {
    let raw = std::fs::read_to_string(state::dashboard_window_id_path()).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (identity, wid) = state::parse_dashboard_window_id(raw);
    (!wid.as_str().is_empty()).then_some((identity, wid))
}

/// How a clipboard copy actually landed, so the status line can be truthful
/// about it rather than optimistic.
enum CopyOutcome {
    /// Written via a system clipboard tool, which exited 0.
    Cli,
    /// No clipboard binary was found, so the OSC 52 escape was emitted as a
    /// best-effort fallback. The terminal sends no acknowledgement, so this
    /// means "the bytes went out", not "the terminal accepted them".
    Osc52Fallback,
}

/// Copy `text` to the system clipboard. Prefers a platform CLI (`pbcopy` on
/// macOS; `wl-copy`/`xclip`/`xsel` on Linux) because its exit code gives a
/// truthful success/failure signal and matches how the rest of the crate shells
/// out (`sleep.rs`, `kitten @`). Falls back to the OSC 52 terminal escape only
/// when no such binary is installed, so the copy still works in a terminal that
/// honours it (e.g. Kitty's default) without depending on one being present.
fn copy_to_clipboard(text: &str) -> std::io::Result<CopyOutcome> {
    // Preference order per platform. pbcopy is always present on macOS; Linux
    // varies by display server (Wayland: wl-copy; X11: xclip/xsel) and may have
    // none installed.
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };

    for &(bin, args) in candidates {
        match try_cli_copy(bin, args, text) {
            Some(Ok(())) => return Ok(CopyOutcome::Cli),
            // The tool ran but failed — surface it rather than masking the
            // problem behind the OSC 52 fallback.
            Some(Err(e)) => return Err(e),
            // Binary absent: try the next candidate.
            None => continue,
        }
    }

    emit_osc52(text)?;
    Ok(CopyOutcome::Osc52Fallback)
}

/// Run `bin args`, piping `text` to its stdin. Returns `None` if the binary
/// isn't available (so the caller tries the next candidate), `Some(Ok(()))` if
/// it ran and exited 0, or `Some(Err(_))` if it ran but failed.
fn try_cli_copy(bin: &str, args: &[&str], text: &str) -> Option<std::io::Result<()>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let spawned = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // Any spawn error (NotFound or otherwise) means "fall through to the next
    // candidate", not "fail the whole copy".
    let mut child = spawned.ok()?;
    // Write the payload, then drop the stdin handle so the tool sees EOF and
    // exits instead of blocking on more input.
    let write_res = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("clipboard tool stdin unavailable"))
        .and_then(|mut stdin| stdin.write_all(text.as_bytes()));
    if let Err(e) = write_res {
        let _ = child.wait();
        return Some(Err(e));
    }
    Some(match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(std::io::Error::other(format!("{bin} exited with {status}"))),
        Err(e) => Err(e),
    })
}

/// Emit the OSC 52 clipboard-write escape to stdout. The escape produces no
/// visible output, so writing it between the key event and the next ratatui
/// frame doesn't disturb the rendered screen.
fn emit_osc52(text: &str) -> std::io::Result<()> {
    write_osc52(&mut std::io::stdout().lock(), text)
}

fn write_osc52(stdout: &mut impl std::io::Write, text: &str) -> std::io::Result<()> {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    // OSC 52: ESC ] 52 ; c ; <base64> BEL  — `c` targets the clipboard selection.
    write!(stdout, "\x1b]52;c;{encoded}\x07")?;
    stdout.flush()
}

struct LaunchCopy {
    is_resume: bool, // selects new_tab_title vs resume_tab_title from config
}

const LAUNCH_COPY_NEW: LaunchCopy = LaunchCopy { is_resume: false };

const LAUNCH_COPY_RESUME: LaunchCopy = LaunchCopy { is_resume: true };

const LAUNCH_COPY_RESTART: LaunchCopy = LaunchCopy { is_resume: true };

/// Where a session spawn lands, from the current [`SessionsLayout`] and the
/// backend's capabilities. This is a **spawn-time policy over the mode**, not the
/// selected window: the per-session anchor is gone (both Stacked arrangements put
/// every session in one shared tab, so there is nothing to anchor to).
///
/// - **Per-tab** ⇒ a fresh tab per session, on both backends.
/// - **Stacked** ⇒ the shared `miao:sessions` tab: floating panes on a backend that
///   floats sessions (zellij, `floating_sessions`), a single `miao:sessions`
///   stack-layout tab on one that stacks windows (Kitty, `window_stacking`). A
///   backend that does neither falls back to a fresh tab per session.
pub(super) fn resolve_spawn_target(caps: Capabilities, layout: SessionsLayout) -> SpawnTarget {
    match layout {
        SessionsLayout::PerTab => SpawnTarget::NewTab,
        SessionsLayout::Stacked => {
            if caps.floating_sessions {
                SpawnTarget::Floating
            } else if caps.window_stacking {
                SpawnTarget::SharedStackTab
            } else {
                SpawnTarget::NewTab
            }
        }
    }
}

/// Expand a session-tab title template: `{agent}` → the backend label,
/// `{basename}` → the cwd's last path component (`<repo>@<worktree>` inside a
/// worktree, so per-tab layout distinguishes two sessions on one repo),
/// `{cwd}` → the full path.
pub(super) fn expand_tab_title(template: &str, agent: AgentKind, cwd: &str) -> String {
    let basename = super::display_basename(cwd);
    template
        .replace("{agent}", agent.label())
        .replace("{basename}", basename.as_ref())
        .replace("{cwd}", cwd)
}

fn launch_window(
    app: &mut App,
    agent: AgentKind,
    cwd: &str,
    host: &HostId,
    copy: &LaunchCopy,
) -> super::launch::WindowLaunch {
    let cfg = config::get();
    let template = if copy.is_resume {
        &cfg.launcher.resume_tab_title
    } else {
        &cfg.launcher.new_tab_title
    };
    super::launch::WindowLaunch {
        local_token: app.window_bindings.begin_attempt(),
        host: host.clone(),
        cwd: cwd.to_string(),
        home: app.home_dir.clone(),
        target: resolve_spawn_target(app.capabilities, app.sessions_layout),
        title: expand_tab_title(template, agent, cwd),
    }
}

fn record_launch_window(
    app: &mut App,
    host: HostId,
    token: String,
    result: terminal::SpawnResult,
    attach_id: &str,
) -> bool {
    let Some(window) = result.window else {
        return false;
    };
    // The host has now recorded the open. A picker opened while the launch
    // was pending may have cached the previous list.
    if !app.is_direct_local(&host) {
        app.invalidate_recent_dirs(&host);
    }
    if app.record_window_binding(host.clone(), token.clone(), window.clone(), attach_id) {
        // Background spawning can receive FailedToStart before Kitty returns
        // the window id. The reload already saw the status transition but had
        // no binding to focus; finish that one-time notification now.
        if host.is_local()
            && app.sessions.iter().any(|s| {
                s.host == host
                    && s.binding_token() == Some(token.as_str())
                    && s.status == state::SessionStatus::FailedToStart
            })
        {
            app.failed_launch_focus_queue.push(window.clone());
        }
        if let Some(tab) = result.tab {
            app.window_tab_cache.insert(window, tab);
        }
        true
    } else {
        false
    }
}

fn start_new_session(
    app: &mut App,
    options: crate::backend::tower_remote::Overrides,
    agent: AgentKind,
    cwd: String,
    host: HostId,
    worktree: Option<String>,
) {
    let spec = OpenSpec {
        agent,
        cwd: cwd.clone(),
        resume: None,
        worktree,
    };
    let Some(backend) = app.backend_for(&host) else {
        app.set_status(format!("Launch failed: unknown host {}", host.0), true);
        return;
    };
    // Preserve queued opens while a host is connecting. The backend fails
    // known-down hosts promptly and bounds an unanswered reservation.
    if matches!(
        backend.conn_state(),
        crate::backend::ConnState::Disconnected | crate::backend::ConnState::Failed(_)
    ) {
        app.set_status(
            format!("Launch failed: host {} is disconnected", host.0),
            true,
        );
        return;
    }
    let owner = match backend {
        Backend::Local(_) => None,
        Backend::Remote(remote) => Some(Arc::clone(remote)),
    };
    let open = backend.new_session_task(spec, options);
    let window = launch_window(app, agent, &cwd, &host, &LAUNCH_COPY_NEW);
    app.record_launch_cwd(&host, &cwd);
    let notice = app.notify(
        Level::Progress,
        format!("Opening session…\n{}: {cwd}", host.0),
    );
    app.launch_notices
        .insert(window.local_token.to_string(), notice);
    app.launches.start(
        super::launch::Request {
            agent,
            window,
            owner,
        },
        open,
    );
}

fn start_resume_session(
    app: &mut App,
    agent: AgentKind,
    cwd: String,
    session_id: String,
    fork: bool,
    host: HostId,
) {
    enum Resumed {
        Running(String, AttachPlan),
        Opened(String, terminal::SpawnResult, Arc<str>),
    }
    let spec = OpenSpec {
        agent,
        cwd: cwd.clone(),
        resume: Some((session_id.clone(), fork)),
        worktree: None,
    };
    let Some(backend) = app.backend_for(&host) else {
        return;
    };
    let owner = match backend {
        Backend::Remote(remote) => Some(Arc::clone(remote)),
        Backend::Local(_) => None,
    };
    let open = backend.resume_session_task(spec);
    let launch = launch_window(app, agent, &cwd, &host, &LAUNCH_COPY_RESUME);
    app.start_operation(
        format!("resume:{}:{session_id}:{fork}", host.0),
        format!("Resuming session…\n{}: {cwd}", host.0),
        None,
        async move {
            let plan = match open.await? {
                ResumePlan::Running {
                    session_name,
                    attach,
                } => {
                    return Ok(Resumed::Running(session_name, attach));
                }
                ResumePlan::Open(plan) => plan,
            };
            let (token, spec) = launch.prepare(plan);
            let result = super::operations::within(terminal::spawn(spec)).await?;
            anyhow::ensure!(
                result.window.is_some(),
                "Resume failed: terminal returned no window id"
            );
            Ok(Resumed::Opened(token, result, launch.local_token))
        },
        move |app, resumed| match resumed {
            Resumed::Running(token, attach) => {
                if let (Some(Backend::Remote(current)), Some(owner)) =
                    (app.backend_for(&host), owner)
                    && Arc::ptr_eq(current, &owner)
                {
                    attach_pool_session(app, host, token, AttachSource::Verified(attach), true);
                }
            }
            Resumed::Opened(token, result, attach_id) => {
                let id = result.window.clone().unwrap();
                if record_launch_window(app, host, token, result, &attach_id) {
                    app.pending_focus_window = Some((id.clone(), Instant::now()));
                    start_focus(app, id);
                }
            }
        },
    );
}

fn poll_launches(app: &mut App, fs_dirty: &mut bool) -> bool {
    let backends = &app.backends;
    let progress = app.launches.poll(
        |request| {
            backends.iter().any(|backend| {
                backend.host_id() == request.window.host
                    // An acknowledged Tower reservation can precede its first
                    // subscription snapshot on a cold connection.
                    && (backend.conn_state().is_connected()
                        || (backend.is_ssh_tower() && matches!(backend.conn_state(), crate::backend::ConnState::Connecting)))
                    && match (backend, &request.owner) {
                        (Backend::Local(_), None) => true,
                        (Backend::Remote(current), Some(owner)) => Arc::ptr_eq(current, owner),
                        _ => false,
                    }
            })
        },
        |spec| super::operations::within(terminal::spawn(spec)),
        Instant::now(),
    );
    let mut changed = progress.changed;
    if changed {
        app.mark_dirty(super::Cursor::FollowSession);
    }
    for finished in progress.finished {
        if let Some(notice) = app.launch_notices.remove(finished.launch_id.as_ref()) {
            match &finished.result {
                Ok(_) => app.notifications.remove(notice),
                Err(error) => {
                    app.update_notification(notice, Level::Error, format!("Launch failed: {error}"))
                }
            }
        }
        match finished.result {
            Ok(result) => {
                record_launch_window(
                    app,
                    finished.host,
                    finished.token.unwrap(),
                    result,
                    &finished.launch_id,
                );
                // The real row may have arrived before the window result. Reload
                // even without a fresh host event so binding and selection settle.
                *fs_dirty = true;
            }
            Err(error) => app.set_status(format!("Launch failed: {error}"), true),
        }
    }
    changed |= app.reconcile_launches(Instant::now());
    changed
}

fn start_close(app: &mut App, wid: WindowId) {
    app.start_background(
        format!("close:{wid}"),
        super::operations::within(async move { terminal::get().close_window(&wid).await }),
        |_, ()| {},
    );
}

fn start_terminal_snapshot(app: &mut App) {
    if app.should_quit {
        return;
    }
    let version = app.mutation_version;
    app.start_background(
        "terminal-snapshot".into(),
        super::operations::within(async { terminal::get().snapshot().await }),
        move |app, tabs| {
            app.refresh_tab_cache(&tabs);
            app.fill_tab_ids_from_cache();
            if app.mutation_version == version {
                prune_detached_from_tabs(app, &tabs);
            }
        },
    );
}

fn start_focus(app: &mut App, id: WindowId) {
    // Deferred focus can belong to a row other than the current selection.
    let key = app
        .sessions
        .iter()
        .find(|s| app.window_id_for_session(s).as_ref() == Some(&id))
        .map(super::flag_key);
    start_focus_for(app, id, key);
}

fn start_focus_for(app: &mut App, id: WindowId, key: Option<super::FlagKey>) {
    app.start_operation(
        format!("focus:{id}"),
        "Focusing session window…".into(),
        None,
        super::operations::within(async move {
            match terminal::get().focus_window(&id).await {
                Ok(()) => Ok(None),
                Err(error) => {
                    let tabs = terminal::get().snapshot().await?;
                    Ok(Some((id, error.to_string(), tabs)))
                }
            }
        }),
        move |app, failed| {
            if let Some((id, error, tabs)) = failed {
                prune_detached_from_tabs(app, &tabs);
                if tabs.iter().any(|tab| tab.windows.contains(&id)) {
                    app.notify(Level::Error, format!("Focus failed: {error}"));
                } else if let Some(action) = key.as_ref().and_then(|key| app.refocus_key(key)) {
                    app.pending_actions.push_back(action);
                }
            }
        },
    );
}

enum AttachSource {
    Pool { force: bool },
    // The conflicting owner can arrive before the first Tower snapshot.
    Verified(AttachPlan),
}

/// Focus the bound window or schedule one attach per host and pool token.
/// Only an interactive attach raises the window. The reconnect sweep and
/// batch attach use the same binding path without moving focus.
fn attach_pool_session(
    app: &mut App,
    host: HostId,
    pool_session: String,
    source: AttachSource,
    focus: bool,
) -> bool {
    if !app.operations.has_capacity() {
        app.notify(
            Level::Warning,
            "Too many operations running; try attaching again shortly".into(),
        );
        return false;
    }
    let row_key = app
        .sessions
        .iter()
        .find(|row| row.host == host && row.binding_token() == Some(pool_session.as_str()))
        .map(super::flag_key);
    if let Some(window) = app
        .window_bindings
        .window_for(&host, &pool_session)
        .cloned()
    {
        if focus {
            start_focus_for(app, window, row_key);
        }
        return false;
    }
    let plan = match source {
        AttachSource::Verified(plan) => Ok(plan),
        AttachSource::Pool { force } => app
            .backend_for(&host)
            .ok_or_else(|| anyhow::anyhow!("unknown host {}", host.0))
            .and_then(|b| b.attach_plan(&pool_session, force)),
    };
    let argv = match plan {
        Ok(AttachPlan { argv }) => argv,
        Err(e) => {
            app.set_status(format!("Cannot attach: {e}"), true);
            return false;
        }
    };
    // Wrap the attach so the window reports its own end (§5) and holds itself
    // open if the attach is refused. This is what makes detachment an *event*:
    // the wrapper's trap fires whether the user closed the window (SIGHUP),
    // detached inside shpool, or the ssh dropped, and the report lands in a
    // directory the dashboard watches — no window-tree polling in the path at
    // all. With no resolvable exe the report is skipped (the periodic prune
    // covers it), but the wrapper still runs: it owns the hold.
    let exe = crate::backend::reporter_exe();
    let key = format!("attach:{}:{pool_session}", host.0);
    if app.operations.contains(&key) {
        return false;
    }
    let attach_id = app.begin_reattach(&host, &pool_session);
    let argv = crate::backend::report_on_exit_argv(
        argv,
        exe.as_deref(),
        &host.0,
        &pool_session,
        &attach_id,
    );
    let spec = SpawnSpec {
        cwd: app.home_dir.clone(),
        // An attach window is a session view, so it gets the current session
        // arrangement: the shared sessions tab in Stacked (floating on zellij,
        // the `miao:sessions` stack tab on Kitty), its own tab in Per-tab.
        target: resolve_spawn_target(app.capabilities, app.sessions_layout),
        command: SpawnCommand::Exec(argv),
        title: Some(format!("{} attach", host.0)),
        // The wrapper holds, not the terminal — kitty's `--hold` runs the user's
        // *login shell* once the command exits (`kitten run-shell`), so every
        // ended attach became a live local fish prompt wearing a session's
        // title, en masse after a sleep dropped every ssh at once. Left to the
        // wrapper, a spent attach's window simply closes.
        hold: false,
        take_focus: false,
        stack: true,
    };
    let selected = app.selected_key();
    app.start_operation(
        key,
        format!("Opening attach window…\n{}: {pool_session}", host.0),
        None,
        super::operations::within(async move {
            let result = terminal::spawn(spec).await?;
            anyhow::ensure!(
                result.window.is_some(),
                "Attach failed: terminal returned no window id"
            );
            Ok(result)
        }),
        move |app, result| {
            let id = result.window.clone().unwrap();
            if !app.record_window_binding(host, pool_session, id.clone(), &attach_id) {
                return;
            }
            if let Some(tab) = result.tab {
                app.window_tab_cache.insert(id.clone(), tab);
            }
            if focus && app.selected_key() == selected {
                start_focus_for(app, id.clone(), row_key);
                app.pending_focus_window = Some((id, Instant::now()));
            }
        },
    );
    true
}

/// Re-open the attach window for a session the dashboard expects to be attached
/// to, after its host came back (§7). Same spawn path as an interactive attach,
/// minus the focus yank: a reconnect restoring five windows must not fight the
/// user for the cursor.
/// End the sessions whose windows the user closed, per `[remote]
/// on_window_close` (`App::pending_session_close`). The same host RPC `X` makes,
/// so the host re-resolves the key to a live pid at signal time.
///
/// Only the ones whose `CLOSE_ON_WINDOW_CLOSE_DELAY` is up go out; the rest stay
/// queued, and are dropped outright if the dashboard exits first — which is the
/// whole point, since a terminal quitting takes the dashboard with it.
///
/// Failure is silent by design. The queue is filled from a *report*, which
/// arrives after the fact and can only ever race the session's own end — a
/// window closed on a host that has since dropped, or a session `X` already
/// killed. There is no keypress to answer here and nothing the user could do
/// about it, so a failed close belongs in the log, not the status line. The
/// count is worth saying: with the default policy a closed tab full of sessions
/// ends all of them at once, and silence about that would be worse.
///
/// The count is of sessions *asked about*, not of hosts that have answered — a
/// closed tab full of remote sessions would otherwise report itself one ssh
/// round trip at a time, long after the windows went. Their rows leave at the
/// same moment for the same reason (see [`start_kill`]).
///
/// Returns whether anything was closed, so the caller can arm the settle reload
/// that picks up the departed rows (the deadline is the loop's own local).
fn close_reported_sessions(app: &mut App, inboxes: &LoopInboxes) -> bool {
    let queued = app.take_due_session_closes(Instant::now());
    if queued.is_empty() {
        return false;
    }
    let mut closed = 0usize;
    for (host, key) in queued {
        if start_kill(app, inboxes, host, key, KillOrigin::WindowClosed, None) {
            closed += 1;
        }
    }
    if closed == 0 {
        return false;
    }
    let plural = if closed == 1 { "session" } else { "sessions" };
    app.set_status(
        format!("Closed {closed} {plural} with their windows"),
        false,
    );
    true
}

fn reattach_session(app: &mut App, host: HostId, pool_session: String) {
    let previously_focused = app.pending_focus_window.clone();
    attach_pool_session(
        app,
        host,
        pool_session,
        AttachSource::Pool { force: false },
        false,
    );
    app.pending_focus_window = previously_focused;
}

/// Attach a window to every session in `targets` — the `Space A` batch. Each is
/// a plain attach: the dashboard filtered the list to sessions nobody else
/// holds, so nothing here can kick another client.
///
/// Focus is deliberately not taken. Restoring a dozen sessions must not fight
/// the user for the cursor a dozen times, and the selection stays where the
/// keypress left it (each attach would otherwise queue its own
/// `pending_focus_window` and the last window to come up would win the cursor).
/// Returns `(attached, total)`.
fn attach_all(
    app: &mut App,
    targets: Vec<(HostId, String)>,
    terminal: &mut DashboardTerminal,
) -> Result<(usize, usize)> {
    let previously_focused = app.pending_focus_window.clone();
    let total = targets.len();
    let mut ok = 0usize;
    for (host, pool_session) in targets {
        // Name the session being attached in the overlay, so a long batch shows
        // progress rather than one frozen frame for the whole run.
        app.attaching = Some(pool_session.clone());
        terminal.draw(|frame| app.draw(frame))?;
        if attach_pool_session(
            app,
            host,
            pool_session,
            AttachSource::Pool { force: false },
            false,
        ) {
            ok += 1;
        }
    }
    app.attaching = None;
    app.pending_focus_window = previously_focused;
    Ok((ok, total))
}

/// How long an action that races a launcher's own state-file write (kill,
/// detach, restart) waits before the forced reload: enough for the launcher to
/// die (a closed window SIGHUPs it, which can beat its own state-file cleanup)
/// or to rewrite its state.
const ACTION_SETTLE: Duration = Duration::from_millis(200);

/// Arm the post-action reload deadline the main loop drains: on expiry it sets
/// `fs_dirty` and clears `last_reload`, so the dead/changed row is picked up
/// promptly (bypassing the debounce) instead of lingering until some unrelated
/// fs event fires.
///
/// Deliberately a deadline, not a sleep: an action handler runs *inline* in the
/// loop, so `await`ing the settle inside it froze the frame for the whole 200ms
/// — the loop can't draw until the handler returns. Arming instead lets the
/// spawned window and the status line paint immediately.
fn arm_settle_reload(settle_reload_at: &mut Option<Instant>) {
    *settle_reload_at = Some(Instant::now() + ACTION_SETTLE);
}

/// How long after the last resize event the logo's kitty images are rebuilt.
/// Rebuilding costs a full re-upload (~1 MB of base64 for the three animated
/// paws), and a drag-resize fires a resize event per frame — so the rebuild
/// waits out a lull and the whole drag collapses into one upload.
const LOGO_RECOMPOSE_SETTLE: Duration = Duration::from_millis(200);

/// Arm the post-resize logo rebuild the main loop drains: on expiry it calls
/// `App::invalidate_logo_graphics`, so the next frame re-uploads the paws and
/// re-places the shown one (see there for why a resize destroys them).
///
/// Deliberately a deadline, not an inline rebuild: re-arming it on every resize
/// event is what turns a drag's worth of events into a single upload, at the
/// cost of a blank paw until the drag settles.
fn arm_logo_recompose(logo_recompose_at: &mut Option<Instant>) {
    *logo_recompose_at = Some(Instant::now() + LOGO_RECOMPOSE_SETTLE);
}

/// Replace one running session with a fresh launcher resumed at the same
/// transcript, spawned into the current [`SessionsLayout`] (the shared
/// `miao:sessions` tab in Stacked, its own tab in Per-tab) — this is how a layout
/// switch migrates an existing session. Returns whether one queued restart
/// advanced; cleanup and its result are handled on later event-loop ticks.
///
/// Miao's Codex launcher can open its replacement window ahead of cleanup.
/// Tower reserves the conversation before opening the window, so its old
/// session must finish teardown first, as for non-Codex agents.
///
/// `spec.kill_old` gates teardown and the eventual window closure. It's true for
/// user-initiated restarts (the session is live, so the old child must be torn
/// down) and false for crash-recovery specs: there the launcher pid is already
/// dead, so the child pid is gone (and possibly reused by an unrelated process)
/// and the recorded window id may collide with an innocent live window after a
/// relaunch — signaling/closing either would hit the wrong target. The backend
/// resolves the opaque session key on its owning host at signal time.
///
/// After a confirmed kill, the close is best-effort, since closing an
/// already-gone window is a no-op (zellij) or an ignored error (kitty). It is
/// not gated on a terminal snapshot. That snapshot cost a `list-panes`, ~20ms
/// **per pane** on zellij (~780ms in a 30-pane session), and bought nothing: an
/// id merely being present proves *some* window has it, which is exactly what a
/// recycled id would look like too, so it never guarded the collision its gate
/// was named for. The real guard is `kill_old`, already false on every path
/// where recycling is possible.
async fn advance_restart(app: &mut App, restarts: &mut super::restart::Restarts) -> bool {
    if !app.operations.has_capacity() {
        return false;
    }
    let ready = app.restart_ready.pop_front();
    let mut job = if let Some((mut job, result)) = ready {
        match result {
            Ok((replacement, result, attach_id)) => {
                let window = result.window.clone();
                if record_launch_window(
                    app,
                    job.spec.host.clone(),
                    replacement.token.clone(),
                    result,
                    &attach_id,
                ) && let Some(id) = window
                {
                    if !job.spec.flags.is_default() {
                        app.pending_flag_restores.insert(id.clone(), job.spec.flags);
                    }
                    app.pending_focus_window = Some((id, Instant::now()));
                }
                job.replacement = Some(replacement);
                job.reuse_replacement = true;
                job
            }
            Err(error) => {
                restarts.finish(job, KillOutcome::Failed(error));
                return true;
            }
        }
    } else if let Some(job) = restarts.next() {
        job
    } else {
        return false;
    };
    let spec = job.spec.clone();
    if !job.cleanup_confirmed && job.window.is_none() {
        job.window = spec
            .window_id
            .clone()
            .and_then(|id| kill_window(app, &spec.host, &spec.key, id, spec.window_pid));
    }
    if job.needs_cleanup_before_launch() {
        match app.backend_for(&spec.host) {
            Some(backend) => restarts
                .wait_for_cleanup(job, backend.kill_session(spec.key, CleanupPolicy::Required)),
            None => restarts.finish(
                job,
                KillOutcome::Failed(format!("Unknown host {}", spec.host.0)),
            ),
        }
        app.set_status("Restarting: waiting for cleanup".into(), false);
        return true;
    }
    // Tower can resume in place under the same binding token. Retire the
    // confirmed old window while its binding still identifies that opening.
    if job.cleanup_confirmed
        && crate::backend::is_tower_key(&spec.key)
        && let Some(window) = job.window.take()
    {
        finish_kill_window(app, &spec.host, window);
    }
    let agent = spec.agent;
    let session_id = spec.session_id;
    let cwd = spec.cwd;
    let host = spec.host;
    let key = spec.key;
    let kill_old = spec.kill_old;

    if !job.reuse_replacement {
        job.launched_at = Some(Instant::now());
        let Some(backend) = app.backend_for(&host) else {
            restarts.finish(job, KillOutcome::Failed(format!("Unknown host {}", host.0)));
            return true;
        };
        let (source, open) = backend.open_session_with_source(OpenSpec {
            agent,
            cwd: cwd.clone(),
            resume: Some((session_id, false)),
            worktree: None,
        });
        let launch = launch_window(app, agent, &cwd, &host, &LAUNCH_COPY_RESTART);
        app.start_operation(
            format!("restart:{}:{key:?}", host.0),
            format!("Restarting session…\n{}: {cwd}", host.0),
            None,
            async move {
                let result = async {
                    let plan = open.await?;
                    let (token, spec) = launch.prepare(plan);
                    let result = super::operations::within(terminal::spawn(spec)).await?;
                    anyhow::ensure!(
                        result.window.is_some(),
                        "Restart failed: terminal returned no window id"
                    );
                    let replacement = super::restart::Replacement { source, token };
                    Ok::<_, anyhow::Error>((replacement, result, launch.local_token))
                }
                .await
                .map_err(|e| e.to_string());
                Ok(result)
            },
            move |app, result| {
                app.restart_ready.push_back((job, result));
            },
        );
        return true;
    }
    if kill_old && !job.cleanup_confirmed {
        match app.backend_for(&host) {
            Some(backend) => {
                restarts.wait_for_cleanup(job, backend.kill_session(key, CleanupPolicy::Required))
            }
            None => restarts.finish(job, KillOutcome::Failed(format!("Unknown host {}", host.0))),
        }
        app.set_status("Restarting: waiting for cleanup".into(), false);
    } else {
        // Crash recovery owns no old process/window. Clear it before completion
        // so a recycled window identifier can never be closed.
        if !kill_old {
            job.window = None;
        }
        restarts.finish(job, KillOutcome::AlreadyGone);
    }
    true
}

fn queue_restarts(app: &mut App, restarts: &mut super::restart::Restarts, specs: Vec<RestartSpec>) {
    let count = restarts.enqueue(specs, |host, replacement| {
        app.backend_for(host)
            .map_or(crate::backend::BindingPresence::Unknown, |backend| {
                backend.binding_presence(replacement.source, &replacement.token)
            })
    });
    app.set_status(
        if count == 0 {
            "A replacement is already pending; wait for it to finish before retrying restart".into()
        } else {
            format!("Restarting {count} {}", super::plural_sessions(count))
        },
        false,
    );
}

// =============================================================================
// Terminal modes
// =============================================================================

/// Enable the terminal modes the dashboard relies on, beyond what
/// `render_backend::init` sets up (raw mode + alt screen): mouse capture, focus
/// reporting, and the kitty keyboard protocol. Returns whether the keyboard
/// enhancement push succeeded, so the caller can pop it symmetrically.
///
/// Armed once at startup and popped once at exit: the terminal stays in these
/// modes (and ratatui stays up) across window focuses and tab switches. They
/// only affect the dashboard's own window, so driving the terminal backend
/// never requires dropping them.
fn enter_terminal_modes() -> bool {
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    // Focus reporting (CSI ?1004h): Kitty sends FocusGained when the user
    // switches to the dashboard's window/tab, which we use to auto-refresh
    // the preview so it reflects the latest output of whatever the user
    // glanced away from. Terminals that don't support it ignore the request.
    let _ = execute!(std::io::stdout(), EnableFocusChange);
    // Opt into the kitty keyboard protocol (DISAMBIGUATE_ESCAPE_CODES) so we
    // receive distinct events for Ctrl+<digit>, which in the legacy encoding
    // either collide with other control codes (Ctrl+3 ≡ Esc) or aren't sent
    // at all (Ctrl+1, Ctrl+9). Terminals that don't support it ignore the
    // request; we pop it on exit.
    execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok()
}

/// Disable the modes `enter_terminal_modes` enabled, in mirror order. Pass the
/// `kb_enhanced` flag it returned so the keyboard push is popped only when it
/// took.
fn leave_terminal_modes(kb_enhanced: bool) {
    if kb_enhanced {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    let _ = execute!(std::io::stdout(), DisableFocusChange);
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
}

// =============================================================================
// Entry point
// =============================================================================

/// Start the dashboard: claim single-instance, take over the terminal, run the
/// loop, and put the terminal back however the loop ended.
///
/// Terminal state is acquired and released here and nowhere else, so a panic or
/// an error inside [`run_app`] still leaves a usable shell behind.
/// Start the dashboard: claim single-instance, take over the terminal, run the
/// loop, and put the terminal back however the loop ended.
///
/// Terminal state is acquired and released here and nowhere else, so a panic or
/// an error inside [`run_app`] still leaves a usable shell behind.
pub async fn run() -> Result<()> {
    check_existing_dashboard()?;

    state::ensure_sessions_dir()?;
    write_dashboard_pid_and_window();

    crate::init_tracing("dashboard");
    super::keybind_log::init();

    // NOTE: the dashboard no longer creates a filesystem watcher of its own.
    // Change notification is behind the backend seam now (§5): each backend
    // reports its own changes through `Backend::subscribe` — the local one from
    // a `notify` watch *it* owns (mirroring how the daemon owns its server-side
    // watch), a remote one from its connection task's mirror pushes. So the run
    // loop asks "did anything change?" once, uniformly, with no filesystem
    // knowledge at all — and pooled-localhost gets there for free, since that
    // backend simply has no watcher to own.

    let mut terminal = super::render_backend::init();
    // No tab label here: the run loop owns it now (it carries the live attention
    // count), and there is nothing to say about a dashboard that hasn't read the
    // sessions yet.
    // Probe the terminal palette for the paw's status tints
    // now: raw mode is on (render_backend::init) so the OSC-4 reply isn't line-buffered,
    // but mouse/focus reporting and the event loop haven't started reading stdin
    // yet, so the reply can't be mistaken for input. Cached for `App::new`.
    super::logo::probe_logo_colors();
    let kb_enhanced = enter_terminal_modes();

    // The restore hook `render_backend::init` installs only disables raw mode
    // and leaves the alt screen — it doesn't know about the modes we just
    // enabled above. Chain
    // a hook that pops them first, then delegates. Without this, a crash
    // leaves focus reporting / mouse capture / kitty keyboard stuck on, and
    // the shell starts receiving focus-out events as ^[[O after exit.
    // (Each `render_backend::init` restacks its own panic hook on top; the leaked
    // extra hooks are harmless — they only run on a panic, which exits anyway.)
    let prior_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave_terminal_modes(kb_enhanced);
        prior_hook(info);
    }));

    // Teardown must run even on an error path.
    let result = run_app(&mut terminal).await;
    // Hand the tab label back. On a multiplexer the label is server-side state
    // that outlives this process, so leaving it would stamp a dead dashboard's
    // count on somebody else's tab (see `Terminal::restore_own_tab_title`).
    if let Err(e) = terminal::get().restore_own_tab_title().await {
        tracing::debug!("restoring the dashboard tab title failed: {e}");
    }
    leave_terminal_modes(kb_enhanced);
    ratatui::restore();

    cleanup_dashboard();
    result
}

/// Everything the dashboard does exactly once, before the loop: build the
/// [`App`], load what it persists, and settle whatever a previous dashboard
/// left behind.
///
/// The order is load-bearing, and each step's comment says why. The two that
/// bite hardest: bindings are seeded from disk *before* the first reload, so
/// that reload's window resolves see them; and the startup drains of bells,
/// detach reports and orphaned panes all run against rows that already exist.
/// A detach report drained here is `Backlog`, never `Live` — a terminal
/// quitting SIGHUPs every attach window on its way out, and reading those as
/// the user closing each one by hand would end the sessions.
async fn start_dashboard() -> App {
    let mut app = App::new();
    // Recover window bindings a previous dashboard left behind so live sessions
    // resolve their windows across a restart (§6). Before the first reload, so
    // that reload's resolves (preview select, tab fill, snapshot) see them.
    app.seed_window_bindings_from_disk();
    // The clipboard bridge's server, if any host is offered it. Before the first
    // connect, so the socket is already there when ssh forwards onto it.
    app.refresh_clipboard_server();
    app.reload_sessions();
    app.load_overrides();
    app.load_recent_cwds();
    app.load_directory_marks();
    app.load_work_tabs();
    // Drain bell sentinels accumulated while the dashboard wasn't running.
    app.apply_bell_signals(state::drain_bell_flag_pids());
    // Same for detach reports: the bindings were just re-seeded from disk, and
    // any attach window that ended while we were down left one of these behind.
    // Without this the stale binding would survive the restart and the row would
    // read as attached until the first snapshot prune.
    // `Backlog`, not `Live`: these are the windows that died while the dashboard
    // was down, and a terminal quitting produces one per attach window on its
    // way out — so `[remote] on_window_close` must not read them as the user
    // closing each window by hand.
    app.apply_detach_reports(state::drain_detach_reports(), ReportOrigin::Backlog);
    // Don't auto-focus pre-existing failed-launch rows at startup — yanking
    // focus the instant the dashboard opens would be jarring. The initial
    // `reload_sessions` above already queued any, so clear it; focusing only
    // happens for failures that occur while the dashboard is live (the loop).
    app.failed_launch_focus_queue.clear();
    // Unlike failed-launch focus, orphaned held panes ARE reaped at startup: the
    // binding seed above queued each dead-local-pid binding's window (a previous
    // dashboard's crashed launcher), and a leaked pane should go regardless of
    // when it leaked. Floating-sessions backend only (the seed gates it).
    for wid in std::mem::take(&mut app.reap_window_queue) {
        start_close(&mut app, wid);
    }

    // Crash recovery: if the previous dashboard left a session snapshot on
    // disk, every entry whose launcher pid is no longer alive is a session
    // that died with it. Offer to restart them in one shot. Always start
    // fresh from this point — `save_session_snapshot` below replaces the file.
    // The snapshot is local-only (crash recovery relaunches via the local spawn
    // path); build the alive set from local pids only, matching, so a remote
    // launcher pid can't numerically alias a dead local one and mask it.
    let alive_pids: HashSet<u32> = app
        .sessions
        .iter()
        .filter(|s| s.host.is_local())
        .map(|s| s.launcher_pid)
        .collect();
    let missing = take_missing_from_snapshot(&alive_pids, app.backends[0].host_id());
    app.prompt_restart_missing(missing);
    app.persistence = Some(super::persistence::Persistence::new());
    for backend in &mut app.backends {
        backend.enable_background_reads();
    }
    app
}

/// One reload pass: re-read every host's rows, then everything that only makes
/// sense once they are fresh — bell sentinels, detach reports, the pending-focus
/// target, the window→tab cache, and the detached-session prune.
///
/// Split out of [`run_app`] because it is the loop's one genuinely long branch,
/// and because the *ordering* inside it is the whole point: each step reads
/// something the step before it established. The caller keeps the debounce
/// bookkeeping (`fs_dirty`, `last_reload`) so the decision to reload stays
/// beside the signals that ask for one.
async fn reload_pass(
    app: &mut App,
    last_detach_prune: &mut Option<Instant>,
    detach_reports_watched: bool,
) {
    // Start or adopt the local scan without waiting for disk. Remote rows and
    // local scan results are read from their in-memory snapshots.
    for backend in &mut app.backends {
        backend.refresh_background_reads();
    }
    app.reload_sessions();
    // Drain bell sentinels written by `miao focus --window-id`
    // *after* reload_sessions so we know which pids are alive.
    app.apply_bell_signals(state::drain_bell_flag_pids());
    // Detach reports, when they have no watcher to wake us with. Their
    // own arm above is the fast path; this is what keeps the sentinels
    // from accumulating in the sessions dir until the next restart on a
    // dashboard whose watcher failed to start. The reap queue is drained
    // just below either way.
    if !detach_reports_watched {
        app.apply_detach_reports(state::drain_detach_reports(), ReportOrigin::Live);
    }
    // Bring just-failed launch windows (direnv blocked, missing agent) to
    // the foreground. `reload_sessions` queued them on the transition
    // into `FailedToStart`; the launcher can't focus its own window (it
    // may be headless/remote), so the dashboard does it here.
    for wid in std::mem::take(&mut app.failed_launch_focus_queue) {
        start_focus(app, wid);
    }
    // Close held panes orphaned by rows that just departed without a clean
    // kill (crash / SIGKILL / state-file gone) — and dead remote-attach
    // panes. `reload_sessions` queues them on row removal, gated on the
    // `floating_sessions` capability (zellij): the held exited pane is an
    // invisible leak buried in the shared sessions tab, inflating every
    // `list-panes`. Best-effort — the pane may already be gone.
    for wid in std::mem::take(&mut app.reap_window_queue) {
        start_close(app, wid);
    }
    // Auto-reattach (§7): a host that just came back gets an attach
    // window respawned for every session the dashboard remembers having
    // one, so a laptop sleep or a broken pipe restores the whole working
    // set without the user re-Entering each row. A session detached
    // deliberately with `D` isn't in the list — that's the distinction
    // the expected-attached flag exists to draw. Done here rather than
    // in `reload_sessions` because it spawns windows.
    for (host, pool_session) in std::mem::take(&mut app.pending_reattach) {
        reattach_session(app, host, pool_session);
    }
    // A host back from an upgrade owes its user everything the restart
    // ended. Resumed, not reattached: the pool session died with the
    // daemon, so what comes back is a new launcher — new pid, new key,
    // new pool name — continuing the same transcript. Every one of them
    // gets a window, including sessions that were detached before, which
    // is why the gate refuses a host another terminal is attached to.
    for host in app.hosts_ready_to_restore() {
        let (specs, survived) = app.take_upgrade_restores(&host);
        let n = specs.len();
        for spec in specs {
            start_resume_session(
                app,
                spec.agent,
                spec.cwd,
                spec.session_id,
                false,
                host.clone(),
            );
        }
        // A survivor is a session the stop was meant to end and did
        // not, so the line says so: it is the difference between "we
        // brought everything back" and "we left one alone rather than
        // fork it", and only the second explains a row that never went
        // away.
        let status = match (n, survived) {
            (0, 0) => None,
            (0, k) => Some(format!(
                "{} upgraded — {k} {} still running, not resumed",
                host.0,
                super::plural_sessions(k)
            )),
            (n, 0) => Some(format!(
                "{} upgraded — resuming {n} {}",
                host.0,
                super::plural_sessions(n)
            )),
            (n, k) => Some(format!(
                "{} upgraded — resuming {n} {}; {k} still running, not resumed",
                host.0,
                super::plural_sessions(n)
            )),
        };
        if let Some(status) = status {
            app.set_status(status, survived > 0);
        }
    }
    // Both consumers below want a terminal snapshot: the tab-cache
    // refresh (a new/moved local window is unresolved) and the remote
    // detach prune (a live remote attachment whose window may have died).
    // Fetch it at most once so a reload needing both pays a single
    // `kitten @ ls`. The detach prune is gated on holding a pooled
    // binding — an unpooled local launcher GCs via the row's own state
    // file, so it must not drive a per-reload snapshot — and further
    // floored to `DETACH_PRUNE_MIN_INTERVAL` so a snapshot-cheap backend
    // aside, a busy zellij tree doesn't pay `list-panes` on every
    // debounced reload. The tab cache is never floored: if it needs the
    // snapshot this pass, the prune rides along on the same data.
    let need_tab_cache = !app.unresolved_local_tab_windows().is_empty();
    let detach_prune = (need_tab_cache || detach_prune_due(*last_detach_prune, Instant::now()))
        && app.has_pooled_windows();
    if need_tab_cache || detach_prune {
        *last_detach_prune = Some(Instant::now());
        start_terminal_snapshot(app);
    }
    app.fill_tab_ids_from_cache();
    app.save_session_snapshot();
}

fn sync_recovery_notices(
    app: &mut App,
    notices: &mut std::collections::HashMap<HostId, super::notifications::NotificationId>,
) -> bool {
    let mut redraw = false;
    let recovering: HashSet<_> = app
        .backends
        .iter()
        .filter_map(|backend| match backend {
            Backend::Remote(remote) if remote.recovering_after_wake() => Some(backend.host_id()),
            _ => None,
        })
        .collect();
    for host in &recovering {
        if !notices.contains_key(host) {
            let id = app.notify(
                Level::Progress,
                format!("Reconnecting after wake or network change…\n{}", host.0),
            );
            notices.insert(host.clone(), id);
            redraw = true;
        }
    }
    notices.retain(|host, id| {
        if recovering.contains(host) {
            return true;
        }
        app.notifications.remove(*id);
        let message = format!("Reconnecting after wake or network change…\n{}", host.0);
        if app.status_msg.as_ref() == Some(&message) {
            app.status_msg = None;
        }
        redraw = true;
        false
    });

    redraw
}

/// Drain everything the loop learns about from somewhere other than the
/// keyboard, and say whether the frame has to be redrawn.
///
/// **The order here is load-bearing, not incidental.** Detach reports run before
/// the reload block so a retired binding is already gone if a reload runs this
/// same iteration; kills are drained above the change-signal sweep so a row
/// restored by an unreachable host is picked up by *this* iteration's reload
/// rather than the next; the host-panel edge sets `hosts_panel_open` before the
/// vitals ask reads it. Reordering these is a behaviour change.
///
/// Everything here is level-triggered or a `try_recv` — nothing blocks, so a
/// quiet tick costs one pass of cheap checks.
async fn drain_background_results(
    app: &mut App,
    inboxes: &mut LoopInboxes,
    detach_reports: &AtomicBool,
    settle_reload_at: &mut Option<Instant>,
    fs_dirty: &mut bool,
    hosts_panel_open: &mut bool,
) -> bool {
    let mut redraw = app.poll_operations();
    if sync_recovery_notices(app, &mut inboxes.recovery_notices) {
        // A successful wake probe resumes the same stream without a Snapshot.
        // Pick up any pushes it served before releasing waiting commands.
        *fs_dirty = true;
        redraw = true;
    }
    if redraw {
        app.write_window_bindings_file();
        app.save_session_snapshot();
    }
    let errors = app
        .persistence
        .as_ref()
        .map(|writer| writer.take_errors())
        .unwrap_or_default();
    for error in errors {
        app.notify(Level::Error, error);
        redraw = true;
    }

    redraw |= poll_launches(app, fs_dirty);
    // An attach window reporting that its session ended — the event that
    // makes detachment prompt without polling the window tree (§5). Handled
    // before the reload block so the retired binding is already gone if a
    // reload runs this same iteration, and outside it because retiring a
    // binding needs no session re-read.
    if detach_reports.swap(false, Ordering::Relaxed)
        && app.apply_detach_reports(state::drain_detach_reports(), ReportOrigin::Live)
    {
        // A report can queue the ended attach's held pane for reaping, and
        // no reload need run this iteration to drain it.
        for wid in std::mem::take(&mut app.reap_window_queue) {
            start_close(app, wid);
        }
        redraw = true;
    }
    // Sessions whose closed window has now waited out its delay. Checked
    // every tick rather than beside the report that queued it: the wait is
    // what makes the queue safe, and it comes due on an iteration that may
    // carry no report and no reload of its own.
    if close_reported_sessions(app, inboxes) {
        arm_settle_reload(settle_reload_at);
        redraw = true;
    }
    // Notice a clipboard server that died and bring it back. One non-blocking
    // `waitpid` when it's wanted and nothing at all when it isn't — cheap
    // enough for every tick, and a tick is the only place it can be seen: a
    // child exiting is not an event any of the channels below carry.
    app.clipboard_server.poll();
    // Kills coming back from the hosts that took them. Drained above the
    // change-signal sweep just below, so a row restored by an unreachable
    // host is picked up by this iteration's reload rather than the next.
    while let Ok(result) = inboxes.kill_rx.try_recv() {
        apply_kill_result(app, result);
        redraw = true;
    }
    inboxes.restarts.observe_pending(&app.sessions);
    while let Some(result) = inboxes.restarts.try_recv() {
        if inboxes.restarts.continue_after_cleanup(&result) {
            redraw = true;
            continue;
        }
        let (message, error) = inboxes.restarts.settle(&result);
        if matches!(
            result.outcome,
            KillOutcome::Signalled | KillOutcome::AlreadyGone
        ) && let Some(window) = result.job.window
        {
            finish_kill_window(app, &result.job.spec.host, window);
        }
        app.set_status(message, error);
        arm_settle_reload(settle_reload_at);
        redraw = true;
    }
    inboxes.restarts.observe_failed(|host, replacement| {
        app.backend_for(host)
            .map_or(crate::backend::BindingPresence::Unknown, |backend| {
                backend.binding_presence(replacement.source, &replacement.token)
            })
    });
    // Advance one replacement per frame; cleanup waits own no App borrow.
    if (!app.should_quit || !app.restart_ready.is_empty())
        && advance_restart(app, &mut inboxes.restarts).await
    {
        arm_settle_reload(settle_reload_at);
        redraw = true;
    }
    // Take each backend's change signal and coalesce (§5). One uniform
    // question per host: the local backend's watcher fires on every state
    // file write, a remote's connection task flips it on a pushed
    // Snapshot/Delta/Removed or a connect/disconnect. A busy session
    // rewrites its state file on every hook event, so without debouncing a
    // burst would queue reloads faster than we can service them and lag the
    // UI by seconds — hence one reload per `reload_min_interval` no matter
    // how many signals arrived.
    for events in &app.backend_events {
        if events.take() {
            *fs_dirty = true;
        }
    }
    // Host utilisation: asked for only while the panel that displays it is
    // open, and only every `VITALS_POLL` (each backend throttles itself, so
    // this can run every iteration). Nothing is measured, sent or woken for
    // the hours the panel is closed — which is most of them.
    //
    // Which is also why *opening* it invalidates: the newest reading a host
    // has is from the last time the panel was up, and on a dim row there is
    // nothing to say that was an hour ago. The panel therefore always opens
    // on the spinner and fills in from the ask below. Done on the edge here
    // rather than in `open_host_edit` so it can't be missed by a second way
    // in.
    let panel_open = app.host_edit.is_some();
    if panel_open {
        redraw |= app.poll_forward_edits();
        if !*hosts_panel_open {
            for backend in &app.backends {
                backend.invalidate_vitals();
            }
        }
        app.refresh_host_codex_settings();
        for backend in &app.backends {
            backend.poll_vitals();
        }
    }
    *hosts_panel_open = panel_open;
    // A reply is redraw-only: it changes no row, so it must not reach the
    // reload path. Taken unconditionally (hence not folded into the `if`
    // above) so a reply that lands as the panel closes drains here instead
    // of banking a stale repaint for whenever it next opens.
    poll_vcs(app, &inboxes.vcs_tx);
    while let Ok(msg) = inboxes.vcs_rx.try_recv() {
        apply_vcs(app, &inboxes.vcs_tx, msg);
        redraw = true;
    }
    redraw |= app.show_vcs_confirmation();
    let vitals_moved = app
        .backend_events
        .iter()
        .fold(false, |acc, e| acc | e.take_vitals());
    if vitals_moved && panel_open {
        redraw = true;
    }
    // Resumable lists finishing their background fetch. Drained
    // unconditionally: a reply for a picker the user has closed or
    // re-scoped is discarded inside `apply_resume_load`, so leaving them
    // queued would only make the *next* picker read a stale answer.
    while let Ok(load) = inboxes.resume_rx.try_recv() {
        apply_resume_load(app, inboxes, load);
        redraw = true;
    }
    // Upgrades finishing. Whichever way one went the host goes back on the
    // air — on the new binary if it landed, on the one it was already
    // running if it didn't.
    while let Ok(report) = inboxes.upgrade_rx.try_recv() {
        finish_host_upgrade(app, report);
        redraw = true;
    }
    redraw
}

/// Keep the preview pane pointed at the selected session and reasonably fresh.
///
/// Three triggers, in the order they have to run: a changed selection retargets
/// the pane, the auto-refresh interval marks it stale, and the debounce is what
/// actually fetches — deferred so a held-down `j` does not put a capture between
/// every keystroke and its echo.
async fn refresh_preview(
    app: &mut App,
    _last_detach_prune: &mut Option<Instant>,
    preview_debounce: Duration,
) -> bool {
    if app.should_quit {
        return false;
    }
    let mut redraw = false;
    // Preview debounce: mark dirty when selection differs from cached preview,
    // then fetch after a short settle period so rapid navigation doesn't block.
    let selected_wid = app.selected_window_id();
    if selected_wid != app.preview_window_id {
        // Clearing on the transition only — subsequent loop iterations
        // during the 200ms debounce window would otherwise redraw
        // continuously without any new content.
        if app.set_preview_text(None) {
            redraw = true;
        }
        app.preview_scroll = 0;
        app.preview_h_scroll = 0;
        if app.preview_dirty_since.is_none() {
            app.preview_dirty_since = Some(Instant::now());
        }
    }
    // Periodic auto-refresh: while the dashboard has terminal focus and
    // the user is following the live tail, re-arm the debounced fetch
    // once per interval so the preview tracks the selected session's
    // output without manual `R` presses.
    let preview_auto_refresh = Duration::from_secs(config::get().polling.preview_auto_refresh_secs);
    if app.wants_preview_auto_refresh(preview_auto_refresh) {
        app.request_preview_refresh();
    }
    if let Some(dirty_at) = app.preview_dirty_since
        && dirty_at.elapsed() >= preview_debounce
    {
        app.preview_dirty_since = None;
        // A backend that can't capture is never asked to
        // (`Capabilities::capture` carries why). The window id is still
        // stamped below, because that is what keeps the selection-mismatch
        // check above from re-arming the debounce on the very next
        // iteration; `preview_fetched_at` deliberately is not, so the
        // auto-refresh timer has nothing to fire on either.
        if let Some(wid) = selected_wid.as_ref().filter(|_| !app.capabilities.capture) {
            app.preview_window_id = Some(wid.clone());
            app.set_preview_text(None);
        } else if let Some(wid) = selected_wid {
            app.preview_fetched_at = Some(Instant::now());
            app.preview_window_id = Some(wid.clone());
            let target = wid.clone();
            app.start_background(
                format!("preview:{wid}"),
                super::operations::within(async move {
                    terminal::get()
                        .capture_text(&wid, PREVIEW_CAPTURE_LINES)
                        .await
                }),
                move |app, text| {
                    if app.selected_window_id().as_ref() == Some(&target) {
                        app.set_preview_text(Some(text));
                    }
                },
            );
        } else {
            app.preview_window_id = None;
            app.set_preview_text(None);
        }
        redraw = true;
    }
    redraw
}

/// Redraw reasons that are not events: things whose rendering changes with the
/// clock rather than with any state the loop was told about.
///
/// Each is an edge check against the value last drawn, so a steady screen costs
/// a handful of comparisons and no frame.
fn redraw_reasons(
    app: &App,
    last_age_label: &mut Option<String>,
    last_error_visible: &mut bool,
    last_blink_phase: &mut Option<bool>,
    last_vitals_phase: &mut Option<usize>,
    last_vcs_phase: &mut Option<usize>,
) -> bool {
    let mut redraw = app
        .message_view
        .as_ref()
        .is_some_and(|v| v.next_tick().is_zero());
    // Redraw when the preview staleness label changes (at most once a
    // minute at its resolution). Nothing else triggers a draw on an
    // otherwise idle dashboard, so the age would freeze on screen.
    let age_label = app.preview_age_label();
    if age_label != *last_age_label {
        *last_age_label = age_label;
        redraw = true;
    }

    // Expire the detail's error even when the session emits no more events.
    let error_visible = app
        .detail_error(crate::state::LauncherState::now())
        .is_some();
    if error_visible != *last_error_visible {
        *last_error_visible = error_visible;
        redraw = true;
    }

    // A walking cat is client-driven (kitty can't move a placement on its
    // own), so keep the frame ticking — each redraw calls render_logo_graphics,
    // which advances the cat — until it leaves the row and clears the flag.
    if app.cat_walking() {
        redraw = true;
    }

    // The header ☁️ blinks while a host is dialing — also client-driven, and
    // on the same terms as the age label: an idle dashboard draws nothing on
    // its own, so a frame per *phase flip* is what animates it. Comparing
    // phases rather than redrawing on "is connecting" keeps that to roughly
    // one frame a second, and the flip back to `None` repaints the settled
    // cloud once, lit.
    let blink_phase = app.connect_blink_phase();
    if blink_phase != *last_blink_phase {
        *last_blink_phase = blink_phase;
        redraw = true;
    }

    // The hosts panel's utilisation spinner, on exactly those terms: a frame
    // per phase change while any host is waiting on a reading, and `None`
    // the rest of the time — including whenever the panel is shut, which is
    // most of the dashboard's life.
    let vitals_phase = app.vitals_spinner_phase();
    if vitals_phase != *last_vitals_phase {
        *last_vitals_phase = vitals_phase;
        redraw = true;
    }

    // The detail panel's checkout spinner, on the same terms: a frame per
    // phase change while the selected row is still being read, and `None`
    // once a snapshot is in (or the panel is shut).
    let vcs_phase = app.vcs_spinner_phase();
    if vcs_phase != *last_vcs_phase {
        *last_vcs_phase = vcs_phase;
        redraw = true;
    }
    redraw
}

/// How long the loop may sleep before its next pass.
///
/// The base is the configured poll interval, tightened while a cat walks so its
/// motion stays smooth. Each clamp exists because nothing else would wake the
/// dashboard for that deadline: an armed settle would land a poll interval late,
/// a session close would fire late, and a dashboard that was only resized would
/// sit with a blank paw until some unrelated event came along.
fn next_wakeup(
    app: &App,
    event_poll: Duration,
    settle_reload_at: Option<Instant>,
    logo_recompose_at: Option<Instant>,
) -> Duration {
    // Completed directory validation queues the launch here. Poll once for
    // buffered user input, then act immediately if there is none.
    if !app.pending_actions.is_empty() || app.launches.has_activation() {
        return Duration::ZERO;
    }
    // Tick fast for cat motion and launch handoffs. A worker's reply must not
    // add a full configured poll interval before starting the attach window.
    let mut poll_timeout =
        if app.cat_walking() || !app.launches.is_empty() || !app.operations.is_empty() {
            event_poll.min(Duration::from_millis(30))
        } else {
            event_poll
        };
    // Never sleep past an armed settle deadline, or the post-action reload
    // would land up to a poll interval late (100ms by default) on top of the
    // settle itself. A zero timeout just makes `poll` a non-blocking check.
    if let Some(t) = settle_reload_at {
        poll_timeout = poll_timeout.min(t.saturating_duration_since(Instant::now()));
    }
    // Nor past a session close coming due, or an idle dashboard would fire
    // the kill up to a poll interval after the delay it was waiting out.
    if let Some(t) = app.next_session_close_due() {
        poll_timeout = poll_timeout.min(t.saturating_duration_since(Instant::now()));
    }
    // Nor past the post-resize logo rebuild: nothing else wakes a dashboard
    // that was only resized, so the paw would stay blank until some
    // unrelated event happened along.
    if let Some(t) = logo_recompose_at {
        poll_timeout = poll_timeout.min(t.saturating_duration_since(Instant::now()));
    }
    // A checkout spinner advances off the wall clock. Sleeping a long poll
    // interval would freeze it between frames.
    if app.vcs_spinner_phase().is_some() {
        poll_timeout = poll_timeout.min(super::draw::VITALS_SPINNER_STEP);
    }
    if let Some(view) = &app.message_view {
        poll_timeout = poll_timeout.min(view.next_tick());
    }
    if let Some(wakeup) = app.notifications.next_wakeup(Instant::now()) {
        poll_timeout = poll_timeout.min(wakeup);
    }
    poll_timeout
}

async fn run_app(terminal: &mut DashboardTerminal) -> Result<()> {
    // reload_sessions writes window bindings, even for an empty dashboard;
    // inspect prior use before start_dashboard can create that evidence.
    let upgrade_notices = super::dashboard_state::DashboardState::default().begin_startup(
        &state::window_bindings_path(),
        super::announcements::ANNOUNCEMENTS,
    );
    let mut app = start_dashboard().await;
    match upgrade_notices {
        Ok(notices) => {
            app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(notices);
        }
        Err(error) => app.set_status(
            format!("Could not track the dashboard version: {error}"),
            true,
        ),
    }
    app.save_session_snapshot();
    let mut inboxes = LoopInboxes::new();

    let cfg = config::get();
    let polling = &cfg.polling;
    let reload_min_interval = Duration::from_millis(polling.fs_reload_debounce_ms);
    let preview_debounce = Duration::from_millis(polling.preview_debounce_ms);
    let event_poll = Duration::from_millis(polling.event_poll_ms);

    let mut fs_dirty = false;
    let mut last_reload: Option<Instant> = None;
    let mut last_detach_prune: Option<Instant> = None;
    // Detach reports: an attach window telling us its session ended. The watcher
    // must outlive the loop, so it is bound here (dropping it stops the watch).
    let detach_reports = Arc::new(AtomicBool::new(false));
    let detach_report_watcher = start_detach_report_watcher(detach_reports.clone());
    // Without a watcher nothing ever flips the flag, so the reports need the
    // reload tick to drain them (see the reload block) — otherwise they pile up
    // in the sessions dir until the next dashboard start.
    let detach_reports_watched = detach_report_watcher.is_some();
    let mut needs_redraw = true;
    let mut last_age_label: Option<String> = None;
    let mut last_error_visible = false;
    // The connecting cloud's blink phase as last drawn: `None` while nothing is
    // dialing, so the steady state costs no frames at all.
    let mut last_blink_phase: Option<bool> = None;
    // Ditto for the hosts panel's utilisation spinner.
    let mut last_vitals_phase: Option<usize> = None;
    // Ditto for the detail panel's checkout spinner.
    let mut last_vcs_phase: Option<usize> = None;
    // Whether the hosts panel was open on the previous pass, so its *opening*
    // can be acted on (see the utilisation block).
    let mut hosts_panel_open = false;
    let mut forwarding_paste = false;
    // The tab label last pushed to the terminal, so the count is only re-sent
    // when it actually moves.
    let mut last_tab_title: Option<String> = None;
    // Deadline armed by an action that races a launcher's state-file write
    // (`arm_settle_reload`); drained at the top of the loop so the action itself
    // never blocks a frame on it.
    let mut settle_reload_at: Option<Instant> = None;
    // Deadline armed by a resize (`arm_logo_recompose`), on which the logo's
    // kitty images are rebuilt — a resize clears the screen, and that frees
    // them terminal-side.
    let mut logo_recompose_at: Option<Instant> = None;
    let mut waiting_to_quit = false;
    loop {
        let wants_paste = app.input_mode == InputMode::HostEdit
            && app
                .host_edit
                .as_ref()
                .is_some_and(|s| s.forward_view.is_some());
        if wants_paste != forwarding_paste {
            if wants_paste {
                let _ = execute!(std::io::stdout(), EnableBracketedPaste);
            } else {
                let _ = execute!(std::io::stdout(), DisableBracketedPaste);
            }
            forwarding_paste = wants_paste;
        }
        // A settle deadline that has come due forces the next reload: re-arm
        // `fs_dirty` and clear `last_reload` so the debounce doesn't defer it.
        if settle_reload_at.is_some_and(|t| Instant::now() >= t) {
            settle_reload_at = None;
            fs_dirty = true;
            last_reload = None;
        }
        // A resize that has settled: rebuild the logo's kitty images. Drained
        // above the draw so the re-upload and the re-place land in one frame.
        if logo_recompose_at.is_some_and(|t| Instant::now() >= t) {
            logo_recompose_at = None;
            app.invalidate_logo_graphics();
            app.agent_logos.invalidate();
            needs_redraw = true;
        }
        needs_redraw |= drain_background_results(
            &mut app,
            &mut inboxes,
            &detach_reports,
            &mut settle_reload_at,
            &mut fs_dirty,
            &mut hosts_panel_open,
        )
        .await;
        // A host asking whether it may download a server. Only taken while
        // nothing else owns the screen: a question left in the channel simply
        // waits, where popping it here would clobber an open picker or a
        // half-typed path — and would stack two hosts' questions on top of each
        // other. The asking task bounds its own wait, so nothing hangs if the
        // user never gets to it.
        if app.input_mode == InputMode::Normal
            && app.upgrade_notices.is_none()
            && app.confirmation.is_none()
            // Skip questions nobody is waiting on any more. A prompt that
            // outlived its timeout while the user was in a picker would
            // otherwise be shown, answered, and silently do nothing — and the
            // *fresh* prompt for the same host is queued right behind it, so
            // the user would be asked the same thing twice.
            && let Some(prompt) = std::iter::from_fn(|| app.consent_prompts.try_recv().ok())
                .find(|p| !p.reply.is_closed())
        {
            app.confirm_action(prompt.question, "allow", Action::GrantConsent(prompt.reply));
            needs_redraw = true;
        }
        if fs_dirty && last_reload.is_none_or(|t| t.elapsed() >= reload_min_interval) {
            fs_dirty = false;
            last_reload = Some(Instant::now());
            reload_pass(&mut app, &mut last_detach_prune, detach_reports_watched).await;
            needs_redraw = true;
        }

        // The same detach prune, on a timer rather than off a reload.
        //
        // Closing an attach window is invisible to every change signal the
        // dashboard has: the pooled session keeps running untouched, so no state
        // file moves and the host pushes no delta. Running the prune only inside
        // the reload branch therefore left the binding in place indefinitely —
        // the row kept resolving to a window that no longer existed, so it
        // showed neither the detached marker nor the detached tier, and `Enter`
        // silently focused a dead window instead of re-attaching.
        //
        // The *worst* case is unchanged — `DETACH_PRUNE_MIN_INTERVAL` already
        // bounded the prune at one snapshot per interval, and both sites share
        // `last_detach_prune` — but the idle case is not, and that is the one
        // that matters: an idle dashboard used to snapshot never, because no
        // reload fired to carry the prune. On zellij a `snapshot()` is
        // `list-panes`, ~20ms per pane (~475ms at 22) awaited inline in this
        // loop, which AGENTS.md is explicit about keeping off recurring paths.
        //
        // So the timer is gated on the dashboard being **focused**. What it
        // detects is a window the user just closed, and the moment that matters
        // is when they look back at the row — within one interval of focusing,
        // which is exactly when this fires. A dashboard sitting in a background
        // tab pays nothing. `focused` starts true and stays true on a terminal
        // without focus reporting, so the gate can only ever *remove* work from
        // a terminal that told us we aren't being watched. Check for pooled
        // windows once per interval; direct launcher windows need no snapshot.
        if app.focused && detach_prune_due(last_detach_prune, Instant::now()) {
            last_detach_prune = Some(Instant::now());
            if app.has_pooled_windows() {
                start_terminal_snapshot(&mut app);
            }
        }

        needs_redraw |= refresh_preview(&mut app, &mut last_detach_prune, preview_debounce).await;

        needs_redraw |= app.notifications.tick(Instant::now());
        needs_redraw |= redraw_reasons(
            &app,
            &mut last_age_label,
            &mut last_error_visible,
            &mut last_blink_phase,
            &mut last_vitals_phase,
            &mut last_vcs_phase,
        );

        if needs_redraw {
            terminal.draw(|frame| app.draw(frame))?;
            // Place/recolour the paw and fire a pending click pulse, after ratatui
            // has flushed the frame so there's no write interleaving. No-op when
            // the terminal can't do graphics. The pulse itself is played by kitty
            // autonomously, so the loop needn't drive frames; the cat walk is the
            // one thing this repaint drives (an advancing placement).
            app.render_logo_graphics();
            let _ = app
                .agent_logos
                .render(&mut std::io::stdout().lock(), app.logo.caps);
            needs_redraw = false;
        }

        // Keep the dashboard's own tab labelled with the attention count, so the
        // tab bar answers "does anything want me?" without switching here at all.
        // Only on change: on a multiplexer this is a subprocess, and the count
        // holds steady for minutes at a time. *After* the draw deliberately — the
        // very first call resolves the dashboard's own tab, which on zellij costs
        // a `list-panes`, and a cosmetic label must not hold up the first frame.
        let tab_title = super::dashboard_tab_title(app.attention_count());
        if !app.should_quit
            && last_tab_title.as_deref() != Some(tab_title.as_str())
            && !app.operations.contains("tab-title")
        {
            let title = tab_title.clone();
            app.start_background(
                "tab-title".into(),
                super::operations::within(async move {
                    terminal::get().set_own_tab_title(&title).await
                }),
                |_, ()| {},
            );
            last_tab_title = Some(tab_title);
        }

        let ready = if fs_dirty { None } else { app.ready_deferred() };
        let poll_timeout = if ready.is_some() {
            Duration::ZERO
        } else {
            next_wakeup(&app, event_poll, settle_reload_at, logo_recompose_at)
        };
        let has_event = event::poll(poll_timeout)?;
        if has_event
            || ready.is_some()
            || app.launches.has_activation()
            || !app.pending_actions.is_empty()
        {
            let maybe_action = if has_event {
                let evt = event::read()?;
                // Any input event can mutate state (selection, status, input mode,
                // scroll offsets, etc.), so redraw on the next iteration — except a
                // bare mouse-motion event, which `handle_mouse` ignores entirely.
                // `EnableMouseCapture` turns on any-motion tracking, so the pointer
                // crossing the dashboard streams `Moved` events; repainting a full
                // frame for each is pure waste. A split-resize `Drag` still repaints,
                // and so does any motion seen while a drag is in progress.
                if !matches!(&evt, Event::Mouse(m)
                if matches!(m.kind, MouseEventKind::Moved) && app.drag.is_none())
                {
                    needs_redraw = true;
                }
                match evt {
                    Event::Key(_) | Event::Mouse(_) | Event::Paste(_) if app.should_quit => None,
                    Event::Key(key) => {
                        // Capture the mode *before* dispatch — handlers can
                        // change input_mode (e.g. `/` -> Search), and we want
                        // to attribute the keystroke to the mode it was pressed
                        // in for frequency analysis.
                        let mode_before = app.input_mode;
                        let confirmation_before =
                            app.confirmation.is_some() && app.upgrade_notices.is_none();
                        let action = app.handle_key(key);
                        super::keybind_log::record(
                            mode_before,
                            confirmation_before,
                            key,
                            action.as_ref(),
                        );
                        action
                    }
                    Event::Paste(text) => {
                        app.paste_port_forward(&text);
                        None
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    Event::FocusGained => {
                        app.focused = true;
                        app.request_preview_refresh();
                        // The user just came back to the dashboard — which is
                        // exactly the move that follows closing an attach window,
                        // and the moment a stale binding starts lying (no detached
                        // marker, no detached tier, `Enter` aiming at a dead
                        // window). Closing a window is invisible to every change
                        // signal we have, so this is the closest thing to an event
                        // for it: arm the prune now instead of waiting out up to a
                        // full `DETACH_PRUNE_MIN_INTERVAL` of heartbeat.
                        arm_detach_prune(&mut last_detach_prune, Instant::now());
                        None
                    }
                    Event::FocusLost => {
                        app.focused = false;
                        app.launches.cancel_activation();
                        None
                    }
                    Event::Resize(_, _) => {
                        // Refresh the cell size (a kitty font-zoom, Ctrl+Shift+=, alters
                        // it — it feeds the cat's sub-cell offset) and arm the logo
                        // rebuild. The images themselves are geometry-independent — a
                        // fixed-size mask kitty rescales into the cell box on its own —
                        // but they don't *survive* a resize: ratatui clears the screen on
                        // one, and kitty frees every image the clear leaves without a
                        // placement (`App::invalidate_logo_graphics`). Re-placing alone
                        // draws nothing and the failure is silent, so the rebuild is not
                        // optional; debouncing it (`arm_logo_recompose`) is what keeps a
                        // drag-resize from re-uploading per event. (Graphics capability
                        // is fixed for the process on kitty, so this never needs to tear
                        // down.)
                        app.logo.caps = terminal::graphics::capability();
                        app.agent_logos.invalidate();
                        arm_logo_recompose(&mut logo_recompose_at);
                        None
                    }
                }
            } else {
                needs_redraw = true;
                app.pending_actions
                    .pop_front()
                    .or_else(|| app.take_launch_focus())
                    .or_else(|| app.take_deferred(ready?))
            };
            if let Some(action) = maybe_action {
                // Paint the keystroke's own effect (the confirm prompt closing,
                // the picker dismissing) *before* running the action: an action
                // handler runs inline in this loop and shells out to the terminal
                // backend, so anything it leaves undrawn reads as a frozen UI for
                // the whole round-trip. `needs_redraw` deliberately stays set —
                // the action's own status line and row changes still get the
                // regular frame at the top of the next iteration.
                terminal.draw(|frame| app.draw(frame))?;
                app.render_logo_graphics();
                let _ = app
                    .agent_logos
                    .render(&mut std::io::stdout().lock(), app.logo.caps);
                match action {
                    Action::FocusWindow(id) => start_focus(&mut app, id),
                    Action::ValidateWorkdir {
                        options,
                        agent,
                        host,
                        cwd,
                        worktree,
                    } => {
                        let remote = match app.backend_for(&host) {
                            Some(Backend::Remote(remote)) => Some(remote.clone()),
                            Some(Backend::Local(_)) => None,
                            None => continue,
                        };
                        let path = cwd.clone();
                        let home = app.home_dir.clone();
                        let dir_exists = app.dir_exists;
                        let generation = app.workdir_generation;
                        let input = app
                            .picker
                            .as_ref()
                            .map(|p| p.picker.input.text().to_string());
                        app.start_operation(
                            format!("validate:{}:{cwd}:{generation}", host.0),
                            format!("Checking directory…\n{}: {cwd}", host.0), None,
                            async move {
                                if let Some(remote) = remote {
                                    remote.check_workdir(path).await
                                } else {
                                    tokio::task::spawn_blocking(move || dir_exists(&cm_core::paths::expand_home(&path, &home)))
                                        .await.map_err(anyhow::Error::from)
                                }
                            },
                            move |app, exists| {
                                if generation != app.workdir_generation || input != app.picker.as_ref().map(|p| p.picker.input.text().to_string())
                                    || !matches!(app.picker.as_ref().map(|p| &p.kind), Some(PickerKind::Workdir { host: current, .. }) if current == &host) { return }
                                if !exists {
                                    if let Some(picker) = &mut app.picker { picker.picker.set_error(format!("Not a directory: {cwd}")); }
                                    return;
                                }
                                app.picker = None;
                                app.launch_options = None;
                                app.close_launcher();
                                app.input_mode = InputMode::Normal;
                                app.pending_actions.push_back(Action::NewSessionSplit { agent, host, cwd, worktree,options });
                            },
                        );
                    }
                    Action::NewSessionSplit {
                        options,
                        agent,
                        cwd,
                        host,
                        worktree,
                    } => {
                        start_new_session(&mut app, options, agent, cwd, host, worktree);
                        // Acknowledge this keystroke before any further terminal
                        // reads or background maintenance on the next pass.
                        terminal.draw(|frame| app.draw(frame))?;
                        let _ = app
                            .agent_logos
                            .render(&mut std::io::stdout().lock(), app.logo.caps);
                    }
                    Action::FetchTabsForMove(window_id) => {
                        app.start_operation(
                            "move-tabs".into(),
                            "Loading tabs…".into(),
                            None,
                            super::operations::within(async { terminal::get().snapshot().await }),
                            move |app, tabs| {
                                app.open_move_tab_picker(window_id, terminal::list_tabs(&tabs));
                            },
                        );
                    }
                    Action::MoveWindow(wid, target) => {
                        let window = wid.clone();
                        app.start_operation(
                            format!("move:{wid}"),
                            "Moving window…".into(),
                            None,
                            super::operations::within(async move {
                                terminal::get().move_window_to_tab(&window, target).await?;
                                if let Some(dash) = terminal::get().current_window() {
                                    terminal::get().focus_window(&dash).await?;
                                }
                                Ok(())
                            }),
                            move |app, ()| {
                                app.window_tab_cache.remove(&wid);
                            },
                        );
                    }
                    Action::FetchResumeList { host } => {
                        // One host's list, chosen by the persisted default host
                        // and switchable in-picker with `Ctrl-h`.
                        start_resume_load(&mut app, &mut inboxes, host, false);
                    }
                    Action::SwitchResumeHost { host } => {
                        start_resume_load(&mut app, &mut inboxes, host, true);
                    }
                    Action::KillSession {
                        host,
                        key,
                        window_id,
                        window_pid,
                    } => {
                        // Route to the session's host, naming it by key: the host
                        // re-resolves that to a live pid immediately before
                        // signalling, so a stale row can't kill a recycled pid.
                        // The row goes at this keystroke rather than when the
                        // host gets round to answering; the answer itself lands
                        // in `apply_kill_result`.
                        start_kill(
                            &mut app,
                            &inboxes,
                            host,
                            key,
                            KillOrigin::Asked,
                            window_id.map(|id| (id, window_pid)),
                        );
                        arm_settle_reload(&mut settle_reload_at);
                    }
                    Action::DetachRemote {
                        host,
                        token,
                        window_id,
                    } => {
                        // Detach ≠ kill: close the local ssh-attach window but send
                        // no signal/RPC, so the pooled session keeps running on the
                        // host. Drop the binding now for instant feedback (the row
                        // stays — still running remotely — just window-less, and
                        // Enter re-attaches). closing the window would also trip the
                        // reload's `prune_detached_sessions`, but doing it here makes
                        // the UI update without waiting for the snapshot.
                        let operation = format!("close:{window_id}");
                        if app.operations.has_capacity() || app.operations.contains(&operation) {
                            app.retire_window_binding(&host, &token);
                        }
                        app.start_operation(
                            operation,
                            format!("Detaching session window {window_id}"),
                            Some("Detached (session still running)".to_string()),
                            super::operations::within(async move {
                                terminal::get().close_window(&window_id).await
                            }),
                            |_, ()| {},
                        );
                        // Re-render the now window-less row and rewrite the
                        // bindings file with the dropped entry.
                        arm_settle_reload(&mut settle_reload_at);
                    }
                    Action::OpenShellTab { host, cwd } => {
                        let shell_command = if app
                            .backends
                            .first()
                            .is_some_and(|local| local.host_id() == host)
                        {
                            app.extra_prefs.local_shell_command.as_deref()
                        } else {
                            app.host_shell_commands.get(&host).map(String::as_str)
                        };
                        let plan = app
                            .backend_for(&host)
                            .ok_or_else(|| anyhow::anyhow!("unknown host {}", host.0))
                            .and_then(|backend| backend.shell_plan(&cwd, shell_command));
                        let (command, spawn_cwd) = match plan {
                            Ok(ShellPlan::Local { cwd, argv }) => (
                                argv.map_or(SpawnCommand::Shell, SpawnCommand::TerminalExec),
                                cwd,
                            ),
                            Ok(ShellPlan::Spawn { argv }) => {
                                (SpawnCommand::Exec(argv), app.home_dir.clone())
                            }
                            Err(error) => {
                                app.notify(Level::Error, format!("Work tab failed: {error}"));
                                continue;
                            }
                        };
                        let key = (host.clone(), cwd.clone());
                        let existing = app.work_tabs.get(&key).cloned();
                        let work_tabs: Vec<_> = app
                            .work_tabs
                            .values()
                            .map(|work| work.tab_id.clone())
                            .collect();
                        let title = app.work_tab_title(&host, &cwd);
                        app.start_operation(
                            format!("shell:{}:{cwd}", host.0),
                            format!("Opening work tab…\n{}: {cwd}", host.0),
                            None,
                            super::operations::within(async move {
                                if let Some(existing) = existing {
                                    let tabs = terminal::get().snapshot().await?;
                                    if existing.is_live(&tabs, &title) {
                                        terminal::get().focus_tab(&existing.tab_id).await?;
                                        return Ok(None);
                                    }
                                }
                                let mut result = terminal::spawn_work_tab(
                                    SpawnSpec {
                                        cwd: spawn_cwd,
                                        target: SpawnTarget::NewTab,
                                        command,
                                        title: Some(title),
                                        hold: false,
                                        take_focus: true,
                                        stack: false,
                                    },
                                    &work_tabs,
                                )
                                .await?;
                                if result.tab.is_none()
                                    && let Some(wid) = &result.window
                                {
                                    let tabs = terminal::get().snapshot().await?;
                                    result.tab = terminal::window_tab_map(&tabs).get(wid).cloned();
                                }
                                Ok(Some(result))
                            }),
                            move |app, result| {
                                if let Some(result) = result {
                                    app.work_tabs.remove(&key);
                                    if let Some(tab_id) = result.tab {
                                        app.work_tabs.insert(
                                            key,
                                            super::WorkTab {
                                                tab_id,
                                                window_id: result.window,
                                            },
                                        );
                                    }
                                    app.save_work_tabs();
                                }
                            },
                        );
                    }
                    Action::ResumeSession {
                        agent,
                        cwd,
                        session_id,
                        fork,
                        host,
                    } => {
                        start_resume_session(&mut app, agent, cwd, session_id, fork, host);
                    }
                    Action::ConfigureCodex { host, config } => {
                        if let Some(backend) = app.backend_for(&host) {
                            let task = backend.set_codex_config(config);
                            app.start_operation(
                                format!("codex-config:{}", host.0),
                                format!("Saving Codex settings…\n{}", host.0),
                                None,
                                async move { task.await.map_err(anyhow::Error::msg) },
                                |app, config| {
                                    if let Some(panel) = &mut app.host_edit {
                                        panel.message = Some(format!(
                                            "Codex: {}. Restart sessions to migrate existing ones.",
                                            config.mode.label()
                                        ));
                                    }
                                    app.refresh_host_codex_settings();
                                },
                            );
                        }
                    }
                    Action::RestartSession(spec) => {
                        queue_restarts(&mut app, &mut inboxes.restarts, vec![spec]);
                    }
                    // The only "yes" that is just an answer. A refusal never
                    // reaches here: `handle_confirmation_key` drops the action, and
                    // the dropped sender is what the waiting task reads as no.
                    Action::GrantConsent(reply) => {
                        let _ = reply.send(true);
                    }
                    Action::VcsPrepare { host, cwd, push } => {
                        prepare_vcs_command(&mut app, &inboxes.vcs_tx, host, cwd, push);
                    }
                    Action::VcsRun(push) => {
                        start_vcs_push(&mut app, &inboxes.vcs_tx, push.host, push.cwd, push.plan);
                    }
                    Action::CopyMessageSelection(text) => {
                        let feedback = match emit_osc52(&text) {
                            Ok(()) => "Selection sent to clipboard".to_string(),
                            Err(e) => format!("Copy failed: {e}"),
                        };
                        if let Some(view) = app.message_view.as_mut() {
                            view.copy_feedback = Some(feedback);
                        }
                    }
                    Action::CopySessionId(sid) => {
                        match copy_to_clipboard(&sid) {
                            Ok(CopyOutcome::Cli) => {
                                app.set_status(format!("Copied session id {sid}"), false)
                            }
                            // No clipboard tool found; the OSC 52 fallback is
                            // unverified, so say so rather than claim success.
                            Ok(CopyOutcome::Osc52Fallback) => app.set_status(
                                format!("Sent session id {sid} to clipboard (no clipboard tool found; via terminal)"),
                                false,
                            ),
                            Err(e) => app.set_status(format!("Copy failed: {e}"), true),
                        }
                    }
                    Action::CopyUpgradeSnippet(text) => {
                        let feedback = match copy_to_clipboard(&text) {
                            Ok(CopyOutcome::Cli) => "Snippet copied".to_string(),
                            Ok(CopyOutcome::Osc52Fallback) => {
                                "Snippet sent to terminal clipboard".to_string()
                            }
                            Err(e) => format!("Copy failed: {e}"),
                        };
                        if let Some(notice) = app.upgrade_notices.as_mut() {
                            notice.copy_feedback = Some(feedback);
                        }
                    }
                    Action::AttachRemoteRunning {
                        host,
                        pool_session,
                        force,
                    } => {
                        attach_pool_session(
                            &mut app,
                            host,
                            pool_session,
                            AttachSource::Pool { force },
                            true,
                        );
                        app.attaching = None;
                    }
                    Action::AttachAll { targets } => {
                        let (ok, total) = attach_all(&mut app, targets, terminal)?;
                        let msg = if ok == total {
                            format!("Opening {ok} attach {}", super::plural_sessions(ok))
                        } else {
                            format!("Opening {ok}/{total} attach windows")
                        };
                        app.set_status(msg, ok != total);
                    }
                    Action::UpgradeHost { host } => start_host_upgrade(&mut app, &inboxes, host),
                    Action::RestartAll { sessions } => {
                        queue_restarts(&mut app, &mut inboxes.restarts, sessions);
                    }
                }
            }
        }

        if app.should_quit {
            // Queue bindings created by this tick before checking writer
            // readiness. Otherwise quitting can discard a just-opened window.
            app.write_window_bindings_file();
            if app.launches.is_empty()
                && app.operations.is_empty()
                && app.persistence.as_ref().is_none_or(|writer| writer.idle())
            {
                break;
            }
            if !waiting_to_quit {
                app.set_status(
                    "Finishing pending operations before quitting…".into(),
                    false,
                );
                needs_redraw = true;
                waiting_to_quit = true;
            }
        }
    }

    // Retire user listeners before the runtime shuts its tasks down. Attached
    // sessions keep the shared SSH master alive after the dashboard exits.
    let mut forward_cleanup = tokio::task::JoinSet::new();
    for backend in &app.backends {
        if let Backend::Remote(remote) = backend {
            remote.retire();
            if let Some(manager) = remote.forwards.clone() {
                forward_cleanup.spawn(async move {
                    manager.shutdown().await;
                });
            }
        }
    }
    while forward_cleanup.join_next().await.is_some() {}

    // Free header and session artwork before we drop the alt screen.
    app.clear_logo_graphics();
    let _ = app.agent_logos.clear(&mut std::io::stdout().lock());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_listed_empty_push_skips_the_review() {
        use crate::backend::vcs::{Outgoing, Plan};
        let tower = |total: Option<u64>| {
            Prepared::Tower(Plan::for_test(total.map(|total| Outgoing {
                commits: Vec::new(),
                total,
            })))
        };
        assert!(super::nothing_to_push(&tower(Some(0))));
        assert!(!super::nothing_to_push(&tower(Some(2))));
        assert!(!super::nothing_to_push(&tower(None)));
        let legacy = |n| {
            let commits = (0..n)
                .map(|_| cm_core::vcs::VcsCommit {
                    time: String::new(),
                    author: String::new(),
                    subject: String::new(),
                })
                .collect();
            Prepared::Legacy(Box::new(cm_core::vcs::PreparedVcsPush::for_test(commits)))
        };
        assert!(super::nothing_to_push(&legacy(0)));
        assert!(!super::nothing_to_push(&legacy(1)));
    }

    use super::*;

    #[test]
    fn wake_recovery_has_one_notice_and_finishes_without_success_popup() {
        let mut app = App::new();
        let host = HostId("wake-host".into());
        let (remote, peer) = crate::backend::test_support::connected(host.clone());
        app.backends.push(Backend::Remote(remote));
        let mut notices = std::collections::HashMap::new();
        peer.set_recovery_active(true);
        assert!(sync_recovery_notices(&mut app, &mut notices));
        let notice = notices[&host];
        assert!(!sync_recovery_notices(&mut app, &mut notices));
        assert_eq!(notices[&host], notice);
        peer.set_recovery_active(false);
        assert!(sync_recovery_notices(&mut app, &mut notices));
        assert!(notices.is_empty());
        assert!(app.status_msg.is_none());
    }

    #[test]
    fn clipboard_escape_preserves_multiline_unicode_text() {
        use base64::Engine as _;
        let text = "first line\nsecond 界e\u{301} line";
        let mut output = Vec::new();
        write_osc52(&mut output, text).unwrap();
        assert!(output.starts_with(b"\x1b]52;c;"));
        assert!(output.ends_with(b"\x07"));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&output[7..output.len() - 1])
            .unwrap();
        assert_eq!(decoded, text.as_bytes());
    }

    #[test]
    fn failed_resume_refresh_keeps_the_last_successful_inventory() {
        let mut app = vcs_app();
        let inboxes = LoopInboxes::new();
        let candidate = crate::agent::ResumeCandidate {
            agent: AgentKind::Claude,
            session_id: "cached-session".into(),
            cwd: "~/project".into(),
            first_prompt: Some("Cached task".into()),
            custom_title: None,
            git_branch: None,
            mtime: std::time::SystemTime::UNIX_EPOCH,
        };
        app.open_resume_picker(HostId::local(), vec![candidate]);
        app.set_picker_loading(true);
        apply_resume_load(
            &mut app,
            &inboxes,
            ResumeLoad {
                seq: 0,
                reseed: false,
                host: HostId::local(),
                candidates: Vec::new(),
                errors: vec!["inventory unavailable".into()],
                cached: false,
                source: None,
            },
        );
        assert!(
            app.picker.is_some(),
            "a failed refresh must retain cached rows"
        );
        assert_eq!(
            app.selected_resume().unwrap().1.session_id,
            "cached-session"
        );
    }

    fn cached_candidate(id: &str) -> crate::agent::ResumeCandidate {
        crate::agent::ResumeCandidate {
            agent: AgentKind::Claude,
            session_id: id.into(),
            cwd: "~/project".into(),
            first_prompt: Some(format!("cached {id}")),
            custom_title: None,
            git_branch: None,
            mtime: std::time::SystemTime::UNIX_EPOCH,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_reopens_immediately_and_refreshes_without_moving_the_selected_session() {
        use crate::protocol::{ClientFrame, ServerFrame};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        for cache_capable in [false, true] {
            let mut app = vcs_app();
            let host = HostId("cached-host".into());
            let (remote, mut peer) = crate::backend::test_support::connected(host.clone());
            app.backends.push(Backend::Remote(remote));
            app.resume_cache
                .insert(host.clone(), vec![cached_candidate("old")]);
            let mut inboxes = LoopInboxes::new();
            start_resume_load(&mut app, &mut inboxes, host.clone(), false);
            // Assert before the request is even answered: rendering the picker
            // and navigating cached rows cannot depend on remote timing.
            assert_eq!(app.selected_resume().unwrap().1.session_id, "old");
            assert!(app.picker.as_ref().unwrap().picker.loading);
            app.picker.as_mut().unwrap().picker.set_text("cached");
            app.picker
                .as_mut()
                .unwrap()
                .picker
                .input
                .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
            let input_cursor = app.picker.as_ref().unwrap().picker.input.cursor();
            let (request, reply) = tokio::time::timeout(Duration::from_secs(10), peer.recv())
                .await
                .expect("cached inventory request");
            let ClientFrame::ListResumable {
                req_id,
                cached_only: true,
                per_agent: true,
                ..
            } = request
            else {
                panic!("expected cache request")
            };
            let fresh = vec![cached_candidate("new"), cached_candidate("old")];
            reply
                .send(ServerFrame::Resumable {
                    req_id,
                    candidates: if cache_capable {
                        Vec::new()
                    } else {
                        fresh.clone()
                    },
                    errors: Vec::new(),
                    cached: cache_capable,
                    tower_codex: false,
                })
                .unwrap();
            let preview = tokio::time::timeout(Duration::from_secs(10), inboxes.resume_rx.recv())
                .await
                .expect("cached inventory reply")
                .unwrap();
            apply_resume_load(&mut app, &inboxes, preview);
            if cache_capable {
                assert_eq!(
                    app.selected_resume().unwrap().1.session_id,
                    "old",
                    "cache miss keeps dashboard's last successful rows"
                );
                let (request, reply) = tokio::time::timeout(Duration::from_secs(10), peer.recv())
                    .await
                    .expect("fresh inventory request");
                let ClientFrame::ListResumable {
                    req_id,
                    cached_only: false,
                    per_agent: true,
                    ..
                } = request
                else {
                    panic!("expected refresh request")
                };
                reply
                    .send(ServerFrame::Resumable {
                        req_id,
                        candidates: fresh,
                        errors: Vec::new(),
                        cached: false,
                        tower_codex: false,
                    })
                    .unwrap();
                let refreshed =
                    tokio::time::timeout(Duration::from_secs(10), inboxes.resume_rx.recv())
                        .await
                        .expect("fresh inventory reply")
                        .unwrap();
                apply_resume_load(&mut app, &inboxes, refreshed);
            }
            assert!(!app.picker.as_ref().unwrap().picker.loading);
            assert_eq!(app.selected_resume().unwrap().1.session_id, "old");
            assert_eq!(
                app.picker.as_ref().unwrap().picker.input.cursor(),
                input_cursor
            );
            assert_eq!(app.resume_cache[&host].len(), 2);
            assert!(
                peer.is_empty(),
                "no extra refresh after a fresh response, including old servers"
            );
        }
    }

    #[test]
    fn resume_reply_from_a_replaced_backend_cannot_repopulate_its_cache() {
        let mut app = vcs_app();
        let host = HostId("replaced-host".into());
        let previous =
            crate::backend::RemoteBackend::unconnected_for_tests(host.clone(), Vec::new());
        let current =
            crate::backend::RemoteBackend::unconnected_for_tests(host.clone(), Vec::new());
        app.backends.push(Backend::Remote(current));
        app.open_resume_picker(host.clone(), vec![cached_candidate("old")]);
        app.resume_cache
            .insert(host.clone(), vec![cached_candidate("old")]);
        let inboxes = LoopInboxes::new();
        apply_resume_load(
            &mut app,
            &inboxes,
            ResumeLoad {
                seq: 0,
                reseed: false,
                host: host.clone(),
                candidates: vec![cached_candidate("wrong-host")],
                errors: Vec::new(),
                cached: false,
                source: Some(super::super::ResumeSource::Remote(
                    std::sync::Arc::downgrade(&previous),
                )),
            },
        );
        assert!(!app.resume_cache.contains_key(&host));
        assert!(app.selected_resume().is_none());
        assert!(!app.picker.as_ref().unwrap().picker.loading);
    }

    #[test]
    fn a_successful_empty_resume_refresh_removes_deleted_sessions() {
        for reseed in [false, true] {
            let mut app = vcs_app();
            let host = HostId::local();
            app.resume_cache
                .insert(host.clone(), vec![cached_candidate("deleted")]);
            app.open_resume_picker(host.clone(), vec![cached_candidate("deleted")]);
            apply_resume_load(
                &mut app,
                &LoopInboxes::new(),
                ResumeLoad {
                    seq: 0,
                    reseed,
                    host: host.clone(),
                    candidates: Vec::new(),
                    errors: Vec::new(),
                    cached: false,
                    source: None,
                },
            );
            assert!(app.resume_cache[&host].is_empty());
            assert!(app.selected_resume().is_none());
            assert_eq!(app.picker.is_some(), reseed);
        }
    }

    #[test]
    fn resume_reply_preserves_agent_and_text_filters_chosen_while_loading() {
        let mut app = vcs_app();
        let mut inboxes = LoopInboxes::new();
        inboxes.resume_seq = 2;
        app.open_resume_picker(HostId::local(), Vec::new());
        app.set_picker_loading(true);
        app.set_resume_agent_filter(Some(AgentKind::Codex));
        app.picker.as_mut().unwrap().picker.set_text("target");
        let reply = |seq| ResumeLoad {
            seq,
            cached: false,
            source: None,
            reseed: false,
            host: HostId::local(),
            errors: Vec::new(),
            candidates: [AgentKind::Claude, AgentKind::Codex]
                .into_iter()
                .map(|agent| crate::agent::ResumeCandidate {
                    agent,
                    session_id: agent.cli_subcommand().into(),
                    cwd: "~/project".into(),
                    first_prompt: Some("target".into()),
                    custom_title: None,
                    git_branch: None,
                    mtime: std::time::SystemTime::UNIX_EPOCH,
                })
                .collect(),
        };
        apply_resume_load(&mut app, &inboxes, reply(1));
        assert!(app.picker.as_ref().unwrap().picker.loading);
        apply_resume_load(&mut app, &inboxes, reply(2));
        let picker = &app.picker.as_ref().unwrap().picker;
        assert!(!picker.loading);
        assert_eq!(picker.input.text(), "target");
        assert_eq!(picker.filtered(), [1]);
        assert_eq!(app.selected_resume().unwrap().1.agent, AgentKind::Codex);
    }

    #[test]
    fn empty_resume_reply_does_not_strand_an_open_selector() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = vcs_app();
        let inboxes = LoopInboxes::new();
        app.open_resume_picker(HostId::local(), Vec::new());
        app.set_picker_loading(true);
        app.open_launch_options();
        apply_resume_load(
            &mut app,
            &inboxes,
            ResumeLoad {
                seq: 0,
                reseed: false,
                host: HostId::local(),
                candidates: Vec::new(),
                errors: vec!["inventory failed".into()],
                cached: false,
                source: None,
            },
        );
        assert!(app.launch_options.is_some());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.launch_options.is_none());
        assert_eq!(app.input_mode, InputMode::Picker);
        let picker = &app.picker.as_ref().unwrap().picker;
        assert!(!picker.loading);
        assert_eq!(
            picker.error.as_deref(),
            Some("List sessions failed: inventory failed")
        );
    }

    fn vcs_app() -> App {
        let mut app = App::new();
        app.detail_visible = false;
        let mut session = crate::state::LauncherState::for_test(
            AgentKind::Claude,
            crate::state::SessionStatus::Idle,
        );
        session.cwd = "/tmp/checkout".to_string();
        app.sessions = vec![session];
        app.mark_dirty(super::super::Cursor::HoldIndex);
        app.table_state.select(Some(0));
        app
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_restart_does_not_open_a_replacement_before_cleanup() {
        use cm_core::protocol::{ClientFrame, ServerFrame};
        let mut app = vcs_app();
        let host = HostId("restart-host".into());
        let (remote, mut peer) = crate::backend::test_support::connected(host.clone());
        app.backends.push(Backend::Remote(remote));
        let mut restarts = super::super::restart::Restarts::default();
        restarts.enqueue(
            vec![RestartSpec {
                agent: AgentKind::Claude,
                host,
                key: state::SessionKey::from_launcher_pid(42),
                window_id: None,
                window_pid: None,
                cwd: "/work/project".into(),
                session_id: "shared-conversation".into(),
                flags: super::super::SessionFlags::default(),
                kill_old: true,
            }],
            |_, _| crate::backend::BindingPresence::Missing,
        );
        let host_reply = tokio::spawn(async move {
            let (request, reply) = peer.recv().await;
            let ClientFrame::KillSession { req_id, .. } = request else {
                panic!("restart opened a second agent before ending the first: {request:?}");
            };
            reply
                .send(ServerFrame::Killed {
                    req_id,
                    ok: false,
                    forced: None,
                    error: Some("cleanup refused".into()),
                })
                .unwrap();
            peer
        });
        advance_restart(&mut app, &mut restarts).await;
        let peer = host_reply.await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(result) = restarts.try_recv() {
                    break result;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiting for refused restart cleanup");
        assert!(matches!(result.outcome, KillOutcome::Failed(_)));
        assert!(result.job.replacement.is_none());
        assert!(
            peer.is_empty(),
            "refused cleanup must never open a replacement"
        );
    }

    #[tokio::test]
    async fn starting_a_session_returns_before_the_rpc_and_keeps_handoffs_responsive() {
        for conn in [
            crate::backend::ConnState::Connecting,
            crate::backend::ConnState::Connected,
        ] {
            let mut app = vcs_app();
            let host = HostId("mock".into());
            let remote = crate::backend::RemoteBackend::unconnected_for_tests(host.clone(), vec![]);
            remote.simulate_link_for_tests(conn, true);
            app.backends.push(Backend::Remote(remote));
            start_new_session(
                &mut app,
                Default::default(),
                AgentKind::Codex,
                "/work/project".into(),
                host,
                None,
            );

            assert_eq!(app.launches.visible(&app.sessions).len(), 1);
            assert!(
                app.launches.selected().is_some(),
                "select before the RPC replies"
            );
            assert!(app.selected_session().is_none());
            assert!(
                app.focus_selected().is_none(),
                "Enter queues without blocking"
            );
            assert_eq!(app.sessions.len(), 1, "a placeholder is not launcher state");
            assert!(
                next_wakeup(&app, Duration::from_secs(1), None, None) <= Duration::from_millis(30)
            );
            // The channel has no server. Its failure is delivered on a later pass,
            // leaving the keystroke free to paint the placeholder immediately.
            tokio::task::yield_now().await;
            let mut fs_dirty = false;
            assert!(poll_launches(&mut app, &mut fs_dirty));
            assert!(app.launches.is_empty());
            assert!(app.launches.selected().is_none());
            assert!(app.take_launch_focus().is_none());
            assert!(
                app.selected_session().is_some(),
                "failure restores a real selection"
            );
            assert!(!fs_dirty, "a failed reservation creates no window");
            assert!(app.window_bindings.is_empty());
        }
    }

    #[test]
    fn a_local_failure_before_the_spawn_reply_still_focuses_its_held_window() {
        let mut app = vcs_app();
        app.sessions[0].host = HostId::local();
        app.sessions[0].launch_id = Some("failed-launch".into());
        app.sessions[0].status = state::SessionStatus::FailedToStart;
        assert!(app.failed_launch_focus_queue.is_empty());
        record_launch_window(
            &mut app,
            HostId::local(),
            "failed-launch".into(),
            terminal::SpawnResult {
                window: Some(WindowId::from(42)),
                tab: None,
            },
            "attempt",
        );
        assert_eq!(app.failed_launch_focus_queue, [WindowId::from(42)]);
        let previous = app
            .sessions
            .iter()
            .map(|s| (super::super::flag_key(s), s.status.clone()))
            .collect();
        assert!(
            app.newly_failed_windows(&previous, &app.sessions)
                .is_empty()
        );
    }

    #[test]
    fn expiring_an_error_redraws_an_otherwise_idle_dashboard() {
        let mut app = vcs_app();
        app.detail_visible = true;
        app.sessions[0].set_last_error(Some("Provider unavailable".into()));
        let mut age = None;
        let mut error_visible = false;
        let mut blink = None;
        let mut vitals = None;
        let mut vcs = None;
        let mut redraw = |app: &App| {
            redraw_reasons(
                app,
                &mut age,
                &mut error_visible,
                &mut blink,
                &mut vitals,
                &mut vcs,
            )
        };
        assert!(redraw(&app));
        assert!(!redraw(&app));
        app.sessions[0].last_error_at = Some(crate::state::LauncherState::now() - 600);
        assert!(redraw(&app), "expiry needs a frame without another event");
        assert!(
            !redraw(&app),
            "an expired error should cost no further frames"
        );
    }

    // A watchdog for missing messages, not a Git performance assertion. Leave
    // room for the production deadline to return its own diagnostic, including
    // on a loaded macOS runner. Paused-clock tests use the same bound virtually.
    async fn vcs_reply(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<VcsMsg>,
        phase: &str,
    ) -> VcsMsg {
        tokio::time::timeout(VCS_COMMAND_TIMEOUT + Duration::from_secs(5), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("no VCS {phase} reply before the watchdog expired"))
            .unwrap_or_else(|| panic!("VCS channel closed during {phase}"))
    }

    #[tokio::test(start_paused = true)]
    async fn vcs_waits_for_push_review_and_preserves_targets_after_navigation() {
        use cm_core::protocol::{ClientFrame, ServerFrame};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = vcs_app();
        let host = HostId("vcs-test".into());
        let cwd = app.sessions[0].cwd.clone();
        let (backend, mut peer) = crate::backend::test_support::connected(host.clone());
        app.backends.push(Backend::Remote(backend));
        app.sessions[0].host = host.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for (push, outgoing) in [(true, true), (true, false), (false, false)] {
            app.sessions[0].cwd = cwd.clone();
            app.input_mode = InputMode::Normal;
            prepare_vcs_command(&mut app, &tx, host.clone(), cwd.clone(), push);
            assert_eq!(app.vcs_commands.len(), 1);
            // A second keystroke warns without starting another command.
            prepare_vcs_command(&mut app, &tx, host.clone(), cwd.clone(), push);
            assert_eq!(app.vcs_commands.len(), 1);
            let id = app.vcs_commands[&(host.clone(), cwd.clone())];
            let plan = Box::new(if push {
                cm_core::vcs::PreparedVcsPush::for_test(if outgoing {
                    vec![cm_core::vcs::VcsCommit {
                        time: "2025-03-05 14:15:16 +0000".into(),
                        author: "Test".into(),
                        subject: "Review this commit".into(),
                    }]
                } else {
                    Vec::new()
                })
                .into()
            } else {
                cm_core::protocol::VcsPlan::from(cm_core::vcs::PreparedVcsPull::for_test())
            });
            let (prepared, ()) = tokio::join!(vcs_reply(&mut rx, "preparation"), async {
                let (request, reply) = peer.recv().await;
                let ClientFrame::PrepareVcs {
                    req_id,
                    cwd: target,
                    push: requested_push,
                    ..
                } = request
                else {
                    panic!("expected VCS preparation");
                };
                assert_eq!(target, cwd);
                assert_eq!(requested_push, push);
                // Navigate while the request is outstanding. Ten virtual seconds
                // exceeds the old test timeout without relying on runner speed.
                app.sessions[0].cwd = "/tmp/elsewhere".into();
                app.input_mode = InputMode::Search;
                tokio::time::sleep(Duration::from_secs(10)).await;
                reply
                    .send(ServerFrame::VcsPrepared {
                        req_id,
                        plan: Some(plan.clone()),
                        error: None,
                    })
                    .unwrap();
            });
            apply_vcs(&mut app, &tx, prepared);
            assert!(app.confirmation.is_none());
            assert_eq!(app.input_mode, InputMode::Search);
            assert_eq!(app.vcs_commands[&(host.clone(), cwd.clone())], id);
            if outgoing {
                assert!(peer.is_empty(), "push ran before confirmation");
                assert!(!app.show_vcs_confirmation(), "search must keep its input");
                app.input_mode = InputMode::Normal;
                assert!(app.show_vcs_confirmation());
                assert!(app.confirmation.is_some());
                assert_eq!(app.input_mode, InputMode::Normal);
                let Some(Action::VcsRun(reviewed)) =
                    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
                else {
                    panic!("confirmation must return the prepared push");
                };
                start_vcs_push(&mut app, &tx, reviewed.host, reviewed.cwd, reviewed.plan);
            }
            let (done, ()) = tokio::join!(vcs_reply(&mut rx, "command"), async {
                let (request, reply) = peer.recv().await;
                let ClientFrame::RunVcs {
                    req_id,
                    cwd: target,
                    plan: submitted,
                    ..
                } = request
                else {
                    panic!("expected VCS command");
                };
                assert_eq!(target, cwd);
                assert_eq!(submitted, plan);
                tokio::time::sleep(Duration::from_secs(10)).await;
                reply
                    .send(ServerFrame::VcsCommandDone {
                        req_id,
                        ok: true,
                        message: if push { "pushed" } else { "pulled 3 commits" }.into(),
                    })
                    .unwrap();
            });
            apply_vcs(&mut app, &tx, done);
            assert!(app.vcs_commands.is_empty());
            assert!(!app.status_is_error);
            assert_eq!(
                app.status_msg,
                Some(vcs_notice(
                    &host,
                    &cwd,
                    if push { "pushed" } else { "pulled 3 commits" }
                ))
            );
            assert!(peer.is_empty(), "duplicate keystroke submitted another RPC");
            assert!(rx.try_recv().is_err(), "unexpected VCS result");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn vcs_missing_preview_does_not_bypass_confirmation() {
        use cm_core::protocol::{ClientFrame, ServerFrame, VcsPlan};
        let mut app = vcs_app();
        let host = HostId("legacy-vcs".into());
        let cwd = "/work/repo".to_string();
        let (backend, mut peer) = crate::backend::test_support::connected(host.clone());
        app.backends.push(Backend::Remote(backend));
        let mut value = serde_json::to_value(VcsPlan::for_test(true)).unwrap();
        value.as_object_mut().unwrap().remove("outgoing_commits");
        let legacy = serde_json::from_value(value).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        prepare_vcs_command(&mut app, &tx, host, cwd, true);
        let (prepared, ()) = tokio::join!(vcs_reply(&mut rx, "legacy preparation"), async {
            let (request, reply) = peer.recv().await;
            let ClientFrame::PrepareVcs { req_id, .. } = request else {
                panic!("expected push preparation");
            };
            reply
                .send(ServerFrame::VcsPrepared {
                    req_id,
                    plan: Some(Box::new(legacy)),
                    error: None,
                })
                .unwrap();
        });
        apply_vcs(&mut app, &tx, prepared);
        assert!(app.vcs_commands.is_empty());
        assert!(app.vcs_pushes.is_empty());
        assert!(app.status_is_error);
        assert!(
            app.status_msg
                .as_deref()
                .unwrap()
                .contains("cannot preview outgoing commits")
        );
        assert!(peer.is_empty(), "missing preview must not execute a push");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn unresponsive_vcs_host_reports_its_timeout_before_the_test_watchdog() {
        let mut app = vcs_app();
        let host = HostId("silent-vcs-test".into());
        let cwd = app.sessions[0].cwd.clone();
        let (backend, mut peer) = crate::backend::test_support::connected(host.clone());
        app.backends.push(Backend::Remote(backend));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        prepare_vcs_command(&mut app, &tx, host, cwd, true);

        // Hold the reply sender open so this exercises the production timeout,
        // not a disconnected channel. Both timers advance without a real wait.
        let (prepared, (_, reply)) =
            tokio::join!(vcs_reply(&mut rx, "silent host preparation"), peer.recv());
        assert!(reply.is_closed());
        assert!(matches!(
            &prepared,
            VcsMsg::PushPrepared { result: Err(_), .. }
        ));
        apply_vcs(&mut app, &tx, prepared);
        assert!(app.vcs_commands.is_empty());
        assert!(app.status_is_error);
        assert!(
            peer.is_empty(),
            "failed preparation must not submit a command"
        );
    }

    #[tokio::test]
    async fn local_vcs_push_and_pull_complete_through_the_run_loop() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q", "-b", "main"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        for args in [
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "initial",
            ],
            vec!["remote", "add", "origin", "."],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let mut app = vcs_app();
        let cwd = root.to_string_lossy().into_owned();
        app.sessions[0].cwd = cwd.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for push in [true, false] {
            prepare_vcs_command(&mut app, &tx, HostId::local(), cwd.clone(), push);
            let prepared = vcs_reply(&mut rx, "local preparation").await;
            match &prepared {
                VcsMsg::PushPrepared { result, .. } => {
                    assert!(push);
                    assert!(result.is_ok(), "push preparation failed: {result:?}");
                }
                VcsMsg::PullPrepared { result, .. } => {
                    assert!(!push);
                    assert!(result.is_ok(), "pull preparation failed: {result:?}");
                }
                _ => panic!("expected a preparation result"),
            }
            apply_vcs(&mut app, &tx, prepared);
            if push {
                assert!(app.confirmation.is_some());
                assert_eq!(app.input_mode, InputMode::Normal);
                let Some(Action::VcsRun(reviewed)) =
                    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
                else {
                    panic!("expected push confirmation");
                };
                start_vcs_push(&mut app, &tx, reviewed.host, reviewed.cwd, reviewed.plan);
            }
            let done = vcs_reply(&mut rx, "local command").await;
            match &done {
                VcsMsg::Command {
                    ok,
                    message,
                    cwd: target,
                    ..
                } => {
                    assert!(ok, "{message}");
                    assert_eq!(target, &cwd);
                }
                _ => panic!("expected a command result"),
            }
            apply_vcs(&mut app, &tx, done);
            assert!(app.vcs_commands.is_empty());
            assert!(!app.status_is_error);
            assert_eq!(
                app.status_msg,
                Some(vcs_notice(
                    &HostId::local(),
                    &cwd,
                    if push { "pushed" } else { "pulled 0 commits" }
                ))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_vcs_preparation_finishes_with_a_persistent_error() {
        let mut app = vcs_app();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        prepare_vcs_command(
            &mut app,
            &tx,
            HostId("removed-host".into()),
            "/tmp/checkout".into(),
            false,
        );
        let prepared = vcs_reply(&mut rx, "disconnected preparation").await;
        apply_vcs(&mut app, &tx, prepared);
        assert!(app.vcs_commands.is_empty());
        assert!(app.status_is_error);
        assert!(app.status_msg.as_deref().unwrap().contains("disconnected"));
        assert!(app.confirmation.is_none());
        // Even a long poll interval wakes for the fade, then the error is idle.
        assert!(
            next_wakeup(&app, Duration::from_secs(60), None, None) <= Duration::from_millis(180)
        );
    }

    #[test]
    fn a_validated_directory_can_launch_without_waiting_for_more_input() {
        let mut app = App::new();
        app.pending_actions.push_back(Action::NewSessionSplit {
            options: Default::default(),
            agent: AgentKind::Codex,
            host: HostId::local(),
            cwd: "/project".into(),
            worktree: None,
        });
        assert_eq!(
            next_wakeup(&app, Duration::from_secs(1), None, None),
            Duration::ZERO
        );
    }

    #[test]
    fn missing_remote_never_resolves_to_local() {
        let app = App::new();
        assert!(matches!(
            remote_reach(&app, &HostId("removed-host".into())),
            RemoteReach::Down
        ));
    }

    #[test]
    fn detach_prune_floor() {
        let now = Instant::now();
        // Never pruned yet → always due.
        assert!(detach_prune_due(None, now));
        // Just pruned → held until the floor elapses.
        assert!(!detach_prune_due(Some(now), now));
        assert!(!detach_prune_due(
            Some(now - DETACH_PRUNE_MIN_INTERVAL + Duration::from_secs(1)),
            now
        ));
        // Floor elapsed → due again.
        assert!(detach_prune_due(Some(now - DETACH_PRUNE_MIN_INTERVAL), now));
    }

    /// Evidence (a focus gain, a preview capture that stopped answering) short-
    /// circuits the heartbeat, but not without a floor of its own: focus events
    /// flap, and every prune it lets through is a `snapshot()`.
    #[test]
    fn evidence_arms_the_prune_but_not_unboundedly() {
        let now = Instant::now();

        // Long enough since the last prune → armed, so the next tick is due.
        let mut last = Some(now - EVIDENCE_PRUNE_MIN_INTERVAL);
        arm_detach_prune(&mut last, now);
        assert!(last.is_none());
        assert!(detach_prune_due(last, now));

        // A second signal moments later is ignored — the stamp stands, and the
        // heartbeat is not yet due.
        let mut last = Some(now);
        arm_detach_prune(&mut last, now);
        assert_eq!(last, Some(now));
        assert!(!detach_prune_due(last, now));

        // Never pruned at all: already armed, and arming again is harmless.
        let mut last = None;
        arm_detach_prune(&mut last, now);
        assert!(last.is_none());
    }
}
