//! Everything captain-miao writes down, and where.
//!
//! Two things live here that are easy to think of as separate and are not:
//! the **paths** under `~/.local/state/captain-miao/` (plus the runtime
//! sockets), and the **records** that go in them — chiefly [`LauncherState`],
//! the one row per session that the whole dashboard is a view of.
//!
//! **The permissions are part of the data model, not an afterthought.** State
//! records the user's prompt text and working directories, so every directory
//! is `0700` and every JSON file `0600`. That is why writes go through
//! [`create_dir_all_private`] and [`write_json_atomic`] and never `fs::write`:
//! the mode is applied by the helper, so a new call site cannot forget it.
//! Daemon sockets always live in [`daemon_dir`], alongside their lock's state
//! root. Launcher and clipboard sockets use `$XDG_RUNTIME_DIR`, falling back
//! to that state subdirectory where unset (macOS) — never `$TMPDIR`, which
//! macOS reaps during long-lived sessions. [`ssh_sock_dir`] is the exception.
//!
//! All of it is safe to delete; each file regenerates or resets.
//!
//! Alongside the JSON there are three **sentinel** mechanisms — bell flags,
//! detach reports, and the dashboard pid/window files — which are files in a
//! watched directory rather than IPC. Each is written by a process that may be
//! dying, may not reach the dashboard, and may be racing a dashboard restart;
//! their docs carry the reasoning.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::agent::AgentKind;
use crate::terminal::{TabId, WindowId};

// =============================================================================
// Paths
// =============================================================================

/// State files carry the user's own prompt text (`first_prompt`/`last_prompt`),
/// working directories, and session ids, so they are owner-only — matching the
/// launcher's 0700 socket dir and private agent config files. Without this they
/// inherit the umask (0755/0644 under the common 022), leaving every prompt
/// readable by any other local user on a shared machine.
const OWNER_ONLY_DIR: u32 = 0o700;
const OWNER_ONLY_FILE: u32 = 0o600;

/// `create_dir_all` with the intermediate *and* final components owner-only.
/// `DirBuilder::mode` applies to every directory it creates, and it is a no-op
/// for one that already exists — so an existing world-readable state dir from an
/// older build is tightened separately by [`harden_dir`].
pub fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(OWNER_ONLY_DIR)
        .create(dir)?;
    harden_dir(dir);
    Ok(())
}

/// Drop group/other bits from an existing directory, so a state dir created by
/// an older captain-miao (0755) is tightened in place on the next run. Best
/// effort: a dir we don't own isn't ours to fix.
fn harden_dir(dir: &Path) {
    if let Ok(meta) = std::fs::metadata(dir) {
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o077));
        }
    }
}

/// `~/.local/state/captain-miao`, honouring `XDG_STATE_HOME`. Created `0700` by
/// [`create_dir_all_private`] wherever it is written to, never here.
pub fn state_dir() -> PathBuf {
    crate::roots::current().state_home().join("captain-miao")
}

/// Where sockets and other runtime-lifetime files live.
///
/// `$XDG_RUNTIME_DIR` when set (Linux: `/run/user/<uid>`, a per-user tmpfs the
/// OS clears at logout) — the right home for these, and used unchanged.
///
/// The fallback — macOS, where that variable is never set — is **not**
/// `$TMPDIR`, which is where it used to point. macOS reaps `/var/folders/…/T`
/// on a periodic sweep, and a launcher's hook socket living there is deleted out
/// from under a session that outlives the sweep. Nothing notices: the launcher's
/// listener stays bound to an unlinked inode, every hook silently fails to
/// connect, and the row freezes at whatever status it last held while the
/// session keeps running for hours. So the fallback goes under [`state_dir`],
/// which nothing reaps. That also drops the `captain-miao-<uid>` namespacing the
/// old path needed: a home directory is already per-user, so there is no shared
/// world-writable dir left for another user to win a race in.
///
/// The trade is that these files now outlive a reboot, where `$TMPDIR` got them
/// cleared for free — so a launcher killed without unwinding leaves an orphan
/// behind. `sweep_dead_launcher_runtime_files` reaps those on the next launch.
/// (ssh's control/forward sockets deliberately stay in [`ssh_sock_dir`]: they
/// live under a much tighter path-length limit, and ssh re-establishes a
/// control master whose socket went missing.)
pub fn runtime_dir() -> PathBuf {
    crate::roots::current()
        .runtime()
        .map(|d| d.join("captain-miao"))
        .unwrap_or_else(|| state_dir().join("run"))
}

/// Where every launcher writes its `{pid}.json`. Also the directory the
/// dashboard watches, and where bell and detach sentinels are dropped.
pub fn sessions_dir() -> PathBuf {
    state_dir().join("sessions")
}

/// [`sessions_dir`], created `0700` if it isn't there yet.
pub fn ensure_sessions_dir() -> Result<PathBuf> {
    let dir = sessions_dir();
    create_dir_all_private(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    // `sessions/` is created recursively, so this also tightens `state_dir()`
    // itself when an older build left it 0755.
    harden_dir(&state_dir());
    Ok(dir)
}

/// Where the dashboard records the window it occupies, so `miao focus` can find
/// it from a session's terminal without any IPC.
pub fn dashboard_window_id_path() -> PathBuf {
    state_dir().join("dashboard-window-id")
}

/// Format the `dashboard-window-id` file payload: the dashboard's window id,
/// prefixed with its terminal-instance identity as `<identity>|<window-id>` when
/// it has one, so the external `focus` process only drives a window in its own
/// namespace (Kitty window ids and zellij pane ids overlap). A bare
/// `<window-id>` when there is no identity.
pub fn format_dashboard_window_id(identity: Option<&str>, window_id: &WindowId) -> String {
    match identity {
        Some(id) => format!("{id}|{window_id}"),
        None => window_id.to_string(),
    }
}

/// Inverse of [`format_dashboard_window_id`], yielding `(identity, window_id)`.
/// Splits on the *last* `|`: a window id is a bare integer and never contains
/// one, while an identity (a zellij session name) might.
pub fn parse_dashboard_window_id(s: &str) -> (Option<String>, WindowId) {
    match s.rsplit_once('|') {
        Some((identity, wid)) => (Some(identity.to_string()), WindowId(wid.to_string())),
        None => (None, WindowId(s.to_string())),
    }
}

/// The dashboard's own pid, for the single-instance check.
pub fn dashboard_pid_path() -> PathBuf {
    state_dir().join("dashboard.pid")
}

/// Singleton lock for `captain-miao server` (mirrors `dashboard.pid`): holds the
/// running server's pid so an `--ensure` start is idempotent.
pub fn server_pid_path() -> PathBuf {
    state_dir().join("server.pid")
}

/// The per-host server's control socket. A remote dashboard reaches it by
/// forwarding this path over ssh; a local one connects to it directly.
pub fn server_sock_path() -> PathBuf {
    daemon_dir().join("server.sock")
}

/// Shared daemon sockets and pool configuration, beside the singleton lock in
/// the state tree. All callers using that lock must choose the same sockets,
/// even when SSH and local login sessions disagree about `XDG_RUNTIME_DIR`.
/// Launcher and clipboard sockets still use [`runtime_dir`].
pub fn daemon_dir() -> PathBuf {
    state_dir().join("run")
}

/// captain-miao's private pty-pool socket. A dedicated path (not shpool's
/// default `$XDG_RUNTIME_DIR/shpool/shpool.socket`) gives the pool its own
/// session namespace. Resolved here — in the shared core — so the server (which
/// binds it) and the client (which lists/attaches over it) can't drift on the
/// path.
pub fn pool_socket_path() -> PathBuf {
    daemon_dir().join("pty-pool.sock")
}

/// The base dir for ssh control/forward sockets, kept as short as possible.
/// These live under the tightest constraint in the codebase: ssh's
/// `ControlMaster` appends a ~17-char random suffix to `ControlPath`, on top of
/// our own hashed name, while macOS caps a `sockaddr_un` path near 104 bytes.
/// So they get their own flat `cm-<uid>` dir under `$TMPDIR` rather than
/// nesting under [`runtime_dir`], whose macOS fallback is a `$HOME`-relative
/// path — longer, and on a networked home directory unable to host a unix
/// socket at all. Being reaped from `$TMPDIR` is survivable here in a way it is
/// not for a launcher's hook socket: ssh simply re-establishes a control master
/// whose socket went missing. `$XDG_RUNTIME_DIR` (short on Linux:
/// `/run/user/<uid>`) is used when present.
pub fn ssh_sock_dir() -> PathBuf {
    crate::roots::current()
        .runtime()
        .map(|d| d.join("miao"))
        .unwrap_or_else(|| {
            let uid = unsafe { libc::getuid() };
            std::env::temp_dir().join(format!("cm-{uid}"))
        })
}

/// A short hex digest of `key`. Used to keep per-host ssh socket / control
/// paths well under the OS `sockaddr_un` limit (~104 bytes on macOS, where the
/// runtime/temp dir is itself a long `/var/folders/...` path) and collision-free
/// across distinct targets (the whole key is hashed, not lossily sanitized).
fn short_hash(key: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    // 48 bits (12 hex) — collision-free for any realistic host count, and short
    // enough to leave margin under the socket-path limit on a long temp dir.
    format!("{:012x}", h.finish() & 0xFFFF_FFFF_FFFF)
}

/// Local socket the dashboard forwards a remote host's server onto (one per
/// host). Hashed-short and under the flat [`ssh_sock_dir`] so the path can't
/// overflow the OS socket-path limit no matter how long the host label is.
pub fn remote_forward_sock(host_label: &str) -> PathBuf {
    ssh_sock_dir().join(format!("r{}.sock", short_hash(host_label)))
}

/// Local socket the dashboard forwards a remote host's Tower daemon onto (one
/// per host), kept short like [`remote_forward_sock`].
pub fn tower_forward_sock(host_label: &str) -> PathBuf {
    ssh_sock_dir().join(format!("t{}.sock", short_hash(host_label)))
}

/// ssh `ControlMaster` socket path for `target`. Hashed (the full target) so two
/// targets never share a control connection, and under the flat [`ssh_sock_dir`]
/// so it + ssh's ~17-char random suffix stays within the socket-path limit.
pub fn ssh_control_path(target: &str) -> PathBuf {
    ssh_sock_dir().join(format!("c{}", short_hash(target)))
}

/// Everything the dashboard persists about itself — pin order, prefs, the
/// default host and agent. Safe to delete; the dashboard resets rather than
/// failing.
pub fn dashboard_overrides_path() -> PathBuf {
    state_dir().join("dashboard-overrides.json")
}

/// Snapshot of every restartable session the dashboard knew about. Written on
/// every reload while running and removed on clean exit, so its presence at
/// startup means the previous dashboard exited unexpectedly — and any entries
/// whose launcher pid is no longer alive are sessions that died with it.
pub fn dashboard_sessions_snapshot_path() -> PathBuf {
    state_dir().join("dashboard-sessions.json")
}

/// The workdir picker's history for *this* machine. A remote host keeps its own,
/// which the dashboard fetches rather than mirroring.
pub fn recent_cwds_path() -> PathBuf {
    state_dir().join("recent-cwds.json")
}

/// Persisted list of recently-used cwds for the workdir picker, most-recent
/// first. Shared by the dashboard (its own list) and the server (which serves
/// this host's list to a remote dashboard, and records into it on launch).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RecentCwds {
    #[serde(default)]
    pub cwds: Vec<String>,
}

/// Remote hosts the dashboard federates, managed in the TUI (add/remove/edit +
/// per-host name color) and persisted here. Mutable runtime state, not static
/// config — like `recent-cwds`/`directory-marks`.
pub fn hosts_path() -> PathBuf {
    state_dir().join("hosts.json")
}

/// User-set icon + color overrides keyed by canonicalized cwd. Sessions
/// without an override fall back to a deterministic (icon, color) pair
/// derived from the path. Edited via the `Space c` popup in the dashboard.
pub fn directory_marks_path() -> PathBuf {
    state_dir().join("directory-marks.json")
}

/// Dashboard-owned `(host, cwd) → tab` map for the work tabs `w` opened. The
/// terminal keeps those tabs alive across a dashboard restart, so persisting the
/// map lets `w` return to an existing work tab instead of spawning a duplicate.
/// Validated lazily against a live snapshot on use (stale entries self-heal), so
/// it's safe to delete (regenerated as `w` is used).
pub fn work_tabs_path() -> PathBuf {
    state_dir().join("work-tabs.json")
}

/// Dashboard-owned projection of `window → (host, launcher_pid, token)` for every
/// session the dashboard has a window for (§6). The dashboard is
/// the sole writer — rebuilt each reload from the live rows + `WindowBindings` —
/// and three readers consume it: the dashboard re-seeds its in-memory bindings
/// from it on startup (recovery across a restart), the external
/// `miao focus --window-id` bell keybind resolves a window→pid through it
/// (replacing the old state-file scan), and the prune loop garbage-collects it.
/// Safe to delete (regenerated next reload).
pub fn window_bindings_path() -> PathBuf {
    state_dir().join("window-bindings.json")
}

/// The host-side per-session flags sidecar (`docs/remote-sessions.md` §9): a
/// map owned by [`crate::session_flags::SessionFlagsStore`], used by both the
/// daemon and direct-local backends. Each entry contains flags and the last
/// observed status, so dashboards agree on pins/bells across restarts.
/// Separate from launcher state to preserve its single-writer rule.
///
/// Store transactions use a stable lock file and atomic replacement.
/// Safe to delete (flags and observation history reset).
pub fn session_flags_path() -> PathBuf {
    state_dir().join("session-flags.json")
}

// =============================================================================
// Process utilities
// =============================================================================

/// Whether a pid is still running, excluding exited but unreaped children.
/// `kill(pid, 0)` alone also succeeds for zombies. Used wherever a recorded
/// pid has to be re-checked rather than trusted — a stale state file, a pool
/// name whose launcher died, a snapshot from a previous dashboard.
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // `kill(pid, 0)` returns 0 when the signal could be sent, but -1/EPERM
    // when the process exists yet is owned by another user. Treat EPERM as
    // alive so we never delete or "restart" a live session's state.
    let r = unsafe { libc::kill(pid as i32, 0) };
    if r != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    !process_has_exited(pid)
}

#[cfg(target_os = "macos")]
fn process_has_exited(pid: u32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the buffer has the size and alignment required by this flavor.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read == size {
        // SAFETY: a complete result initializes every field we read.
        return unsafe { info.assume_init() }.pbi_status == libc::SZOMB;
    }
    // macOS excludes zombies from this query and returns ESRCH for them, as
    // it does for a process reaped between our probes. Permission errors and
    // incomplete results are unknown, never evidence to discard a live row.
    read <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn process_has_exited(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .is_some_and(|stat| proc_stat_has_exited(&stat))
}

#[cfg(any(test, target_os = "linux"))]
fn proc_stat_has_exited(stat: &str) -> bool {
    // comm may itself contain whitespace or parentheses; state follows its
    // final closing parenthesis. Preserve rows on unreadable/malformed input.
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_ascii_whitespace().next())
        .is_some_and(|status| matches!(status, "Z" | "X" | "x"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_has_exited(_pid: u32) -> bool {
    false
}

// =============================================================================
// Attach guards (shared by miao-server and miao-client)
// =============================================================================

/// Exit code of `attach` when the pool session already has a client attached.
/// libshpool's own busy refusal exits 0 — indistinguishable from a clean
/// detach to anything watching the attach process — so the wrappers pre-check
/// and refuse with this code instead.
pub const ATTACH_EXIT_BUSY: i32 = 43;

/// Exit code of `attach` when no live captain-miao session owns the pool
/// name. Attaching anyway would make libshpool *resurrect* the name as a bare
/// login shell: a session whose command died while detached is never removed
/// from shpool's table, and a name-attach to it (or to an unknown name)
/// silently creates a fresh shell wearing the `cm-…` name.
pub const ATTACH_EXIT_STALE: i32 = 44;

/// A pool `List` reports Attached while the retiring client's relay threads
/// still hold the session lock. Give that handoff time to finish only when
/// the kernel-reported peer has exited or the pool recorded its disconnect. A live or unidentified
/// holder keeps the normal busy refusal; stealing remains explicit.
#[cfg(feature = "pool-client")]
pub fn list_pool_for_attach(
    name: &str,
    force: bool,
    mut list: impl FnMut() -> anyhow::Result<Vec<shpool_protocol::Session>>,
) -> anyhow::Result<Vec<shpool_protocol::Session>> {
    use std::time::{Duration, Instant};
    // The pool's supervisor wakes every 300 ms to join a disconnected relay.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let sessions = list()?;
        let draining = !force
            && sessions.iter().find(|s| s.name == name).is_some_and(|s| {
                matches!(s.status, shpool_protocol::SessionStatus::Attached)
                    && match s.attachments.as_slice() {
                        // The hook records a detach before releasing the lock.
                        [] => s
                            .last_connected_at_unix_ms
                            .zip(s.last_disconnected_at_unix_ms)
                            .is_some_and(|(connected, disconnected)| disconnected >= connected),
                        clients => clients
                            .iter()
                            .all(|client| client.pid > 0 && !is_process_alive(client.pid as u32)),
                    }
            });
        if !draining || Instant::now() >= deadline {
            return Ok(sessions);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The live captain-miao session bound to pool session `name`: a state file
/// carrying `pool_session == name` whose launcher process is still alive.
/// `alive` is injected ([`is_process_alive`] in production) so the policy is
/// testable without real processes.
pub fn find_live_pool_session<'a>(
    states: &'a [LauncherState],
    name: &str,
    alive: impl Fn(u32) -> bool,
) -> Option<&'a LauncherState> {
    states
        .iter()
        .find(|s| s.pool_session.as_deref() == Some(name) && alive(s.launcher_pid))
}

/// The daemon pid encoded in a pool session name.
///
/// The server mints `cm-<agent>-<daemon-pid>-<seq>` so a name is unique to
/// the process that owns the pty. The pool lives *in* that process: a later
/// daemon has a new pid, the old names are unattachable, and any launcher
/// still wearing one is an orphan. `None` for a name that isn't in that
/// shape (tests, a hand-set `--pool-session`).
pub fn pool_session_daemon_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("cm-")?;
    let mut parts = rest.rsplitn(3, '-');
    let seq = parts.next()?;
    let pid = parts.next()?;
    let agent = parts.next()?;
    if seq.is_empty() || agent.is_empty() {
        return None;
    }
    seq.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// Whether the daemon that minted `minting` is gone, so a pooled launcher
/// wearing that name should exit rather than sit around unattachable.
///
/// `alive` and `current_daemon` are injected so the policy is testable without
/// `/proc`. Production passes [`is_process_alive`] and the pid in
/// [`server_pid_path`].
///
/// Two independent facts, either enough:
/// * the minting pid itself is dead (the usual daemon restart / crash);
/// * a *different* live pid is recorded as the daemon — the minting number
///   was reused by something that is not the pool.
pub fn minting_pool_daemon_is_gone(
    minting: u32,
    alive: impl Fn(u32) -> bool,
    current_daemon: Option<u32>,
) -> bool {
    !alive(minting) || matches!(current_daemon, Some(pid) if pid != minting && alive(pid))
}

/// Pid recorded in [`server_pid_path`], if the file is readable and numeric.
/// Does not check liveness — the caller does, because a stale file naming a
/// dead pid must not look like a replacement daemon.
pub fn recorded_daemon_pid() -> Option<u32> {
    std::fs::read_to_string(server_pid_path())
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Launcher pids that belong to the pty pool. Used by the daemon to SIGTERM
/// leftovers: a process that is only now starting hosts no sessions, and
/// `daemon stop` promises the pool goes with it.
pub fn pooled_launcher_pids(states: &[LauncherState]) -> Vec<u32> {
    states
        .iter()
        .filter(|s| s.pool_session.is_some())
        .map(|s| s.launcher_pid)
        .collect()
}

/// Launch-time mode fallback for a *plain reattach* to an older pool daemon,
/// which replays no modes. An updated daemon replaces this guess with the live
/// state tracked by [`crate::terminal_modes::TerminalModes`]. Composed from the
/// flags stamped on [`LauncherState`] and written to the attach client's tty
/// around libshpool's relay: enter *before* it (so the SIGWINCH repaint lands
/// in a fully set-up terminal), leave after it returns — putting a CLI user's
/// shell, or the attach wrapper's exit report, back on a terminal in its default
/// modes.
/// Never written on the create path, where the agent's own startup sets up
/// this very terminal.
/// [`crate::terminal_modes::AttachTerminalGuard`] handles cleanup even when
/// libshpool exits the process without returning from its relay.
///
/// The recipes live behind `AgentKind` and are verified against Grok 1.0.5
/// and Codex 0.153.4 startup (probed on scripted ptys):
///
/// * `alt_screen` — Grok's DECSET 1049 plus mouse tracking in both grades and
///   encodings (1000/1002/1003 + 1015/1006 — without these the terminal turns
///   a scrollwheel on the alt screen into arrow-key input). Codex starts on
///   the primary screen and consumes no mouse tracking, so it gets neither.
/// * `input_modes` — focus reporting (1004) and bracketed paste (2004),
///   restored for both agents independently of the screen switch.
/// * `keyboard_flags` — the kitty keyboard protocol push: Grok's `ESC[>3u`,
///   or Codex's portable subset `ESC[>5u` (see `agents::codex`). Pushed after
///   the screen switch because kitty keeps a separate enhancement stack per
///   screen; leave pops it from that same stack. Codex also resets
///   modifyOtherKeys so it cannot compete with CSI-u reporting.
///
/// Leave resets the modes, returns from the alternate screen when entered,
/// and shows the cursor. DECTCEM is not in the 1049 save/restore, and a detach
/// mid-frame can leave the shell's cursor hidden on either screen.
///
/// A duplicate of any of these is harmless: terminals guard the 1049 switch
/// on their current buffer, DECSET/DECRST of a mode already in that state is
/// a no-op, and a pop of an empty enhancement stack is ignored.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ReattachPrime {
    pub(crate) alt_screen: bool,
    pub(crate) input_modes: bool,
    pub(crate) keyboard_flags: u8,
    pub(crate) reset_modify_other_keys: bool,
}

impl ReattachPrime {
    pub fn of(state: &LauncherState) -> Self {
        state
            .agent
            .reattach_prime(state.alt_screen, state.kitty_keyboard)
    }

    /// Write the enter set to this process's stdout — the attach client's
    /// tty. Best-effort and tty-gated: a redirected stdout gets nothing, and
    /// the attach itself is left to succeed or fail on its own terms.
    pub fn enter(self) {
        write_to_tty(&self.enter_sequence());
    }

    fn enter_sequence(self) -> Vec<u8> {
        let mut seq: Vec<u8> = Vec::new();
        if self.alt_screen {
            seq.extend_from_slice(
                b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h",
            );
        }
        if self.input_modes {
            seq.extend_from_slice(b"\x1b[?1004h\x1b[?2004h");
        }
        if self.reset_modify_other_keys {
            seq.extend_from_slice(b"\x1b[>4;0m");
        }
        if self.keyboard_flags != 0 {
            seq.extend_from_slice(format!("\x1b[>{}u", self.keyboard_flags).as_bytes());
        }
        seq
    }

    /// Write the leave set: the enter set undone, in reverse.
    pub fn leave(self) {
        write_to_tty(&self.leave_sequence());
    }

    fn leave_sequence(self) -> Vec<u8> {
        let mut seq: Vec<u8> = Vec::new();
        if self.keyboard_flags != 0 {
            seq.extend_from_slice(b"\x1b[<u");
        }
        if self.reset_modify_other_keys {
            seq.extend_from_slice(b"\x1b[>4;0m");
        }
        if self.input_modes {
            seq.extend_from_slice(b"\x1b[?2004l\x1b[?1004l");
        }
        if self.alt_screen {
            seq.extend_from_slice(
                b"\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1049l",
            );
        }
        if self.alt_screen || self.input_modes {
            seq.extend_from_slice(b"\x1b[?25h");
        }
        seq
    }
}

fn write_to_tty(seq: &[u8]) {
    use std::io::{IsTerminal, Write};
    if seq.is_empty() {
        return;
    }
    let mut out = std::io::stdout();
    if !out.is_terminal() {
        return;
    }
    let _ = out.write_all(seq);
    let _ = out.flush();
}

// =============================================================================
// JSON file helpers
// =============================================================================

/// Atomic write: serialize to pretty JSON, write to `<path>.tmp`, then rename.
/// Returns Err if serialization, write, or rename fails.
///
/// The temp file is created 0600 (see [`OWNER_ONLY_FILE`]) and `rename` carries
/// the mode across, so the visible file is never briefly world-readable — and
/// `.mode()` only applies when *creating*, so an existing file from an older
/// build is re-chmod'd explicitly.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    use std::io::Write;

    let json = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(OWNER_ONLY_FILE)
        .open(&tmp)?;
    f.write_all(json.as_bytes())?;
    f.set_permissions(std::fs::Permissions::from_mode(OWNER_ONLY_FILE))?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Write `contents` to `path` with the parent dir `0700` and the file `0600`.
///
/// The plain-text counterpart to [`write_json_atomic`], for the config files
/// captain-miao authors for libshpool. Not atomic — these are regenerated
/// wholesale before the process that reads them starts, so there is no reader
/// to catch a partial write — but the mode matters just as much: the attach
/// config names the environment variables a session forwards, which on a shared
/// machine tells every other local user which secrets are in play.
///
/// `.mode()` only applies when *creating*, so an existing file from an older
/// build is re-chmod'd explicitly, exactly as [`write_json_atomic`] does.
pub fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        create_dir_all_private(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(OWNER_ONLY_FILE)
        .open(path)?;
    f.write_all(contents.as_bytes())?;
    f.set_permissions(std::fs::Permissions::from_mode(OWNER_ONLY_FILE))?;
    Ok(())
}

/// Read + parse JSON, returning None if the file is missing or malformed.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Truncate `s` to at most `max` characters (on a char boundary), appending an
/// ellipsis when it was shortened. Newlines are preserved within the budget.
fn snippet(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Identifies the host a session lives on. `"local"` for in-process sessions;
/// a user-chosen label per remote host. The dashboard tags each session with
/// its host during reload (it's never serialized — the launcher and server
/// don't know it), so flags/selection can key on `(host, launcher_pid)` and not
/// collide a remote pid with a local one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostId(pub String);

impl HostId {
    pub fn local() -> Self {
        HostId("local".to_string())
    }
    pub fn is_local(&self) -> bool {
        self.0 == "local"
    }
}

impl Default for HostId {
    fn default() -> Self {
        HostId::local()
    }
}

impl std::fmt::Display for HostId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// =============================================================================
// Session status
// =============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// What a session is doing. The dashboard's central axis: it drives the row's
/// colour, whether the row counts as needing attention, whether the sort lifts
/// it, and whether it holds the machine awake.
///
/// The launcher owns every transition. Where a backend keeps its own session
/// file that file is authoritative and is mirrored rather than edge-tracked;
/// refinement against it is demote-only apart from `Idle`, which the file also
/// promotes (a queued prompt fires no hook when it is dequeued). Each variant's
/// doc says which evidence produces it.
pub enum SessionStatus {
    Starting,
    /// The backend has no current activity observation. This is neither
    /// evidence of work nor evidence that the session is safe to restart.
    Unknown,
    Active,
    Compacting,
    Compacted,
    /// The turn ended. Launchers emit this when no background work remains;
    /// dashboards also use it for tasks matching the user's Idle command list
    /// and fresh native Codex processes awaiting their first Tower hook.
    ///
    /// The **only** rest status the agent's own session file may promote back to
    /// `Active` on its own word (`launcher::reconcile_activity`). It has to be:
    /// a *queued* prompt's `UserPromptSubmit` fires when the prompt is queued —
    /// mid-turn, on a row already `Active` — and nothing fires when it is later
    /// dequeued, so the turn a flushed queue starts is announced nowhere but
    /// that file. Every other promotion needs corroboration from outside it (see
    /// `launcher::promote_stale_background`).
    #[serde(alias = "background_server", alias = "review_pending")]
    Idle,
    /// The turn ended with background work still running. The dashboard can
    /// treat its reported commands as Idle using the user's idle-task list.
    BackgroundActive,
    WaitingForApproval,
    WaitingForDecision,
    /// The launch never produced an agent: `direnv` blocked on the session's
    /// `.envrc`, the agent binary was missing, or the spawn failed. The launcher
    /// holds the (`--hold`'d) window open and keeps this row visible — carrying
    /// `last_error` — until the user closes the window or kills the row, so a
    /// failed start is a first-class, dismissable row rather than a silently
    /// reaped one. Has no `child_pid` (no agent ever ran).
    FailedToStart,
}

impl SessionStatus {
    /// Every status variant — kept exhaustive so the dashboard can size its
    /// Status column from the longest `label()` without hardcoding a width.
    /// Add new variants here when extending the enum.
    pub const ALL: &'static [SessionStatus] = &[
        SessionStatus::Starting,
        SessionStatus::Unknown,
        SessionStatus::Active,
        SessionStatus::Compacting,
        SessionStatus::Compacted,
        SessionStatus::Idle,
        SessionStatus::BackgroundActive,
        SessionStatus::WaitingForApproval,
        SessionStatus::WaitingForDecision,
        SessionStatus::FailedToStart,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Unknown => "Unknown",
            Self::Active => "Active",
            Self::Compacting => "Compacting",
            Self::Compacted => "Compacted",
            Self::Idle => "Idle",
            Self::BackgroundActive => "Task",
            Self::WaitingForApproval => "Approval",
            Self::WaitingForDecision => "Decision",
            Self::FailedToStart => "Failed",
        }
    }

    /// Longest `label()` across all variants — the only valid source of truth
    /// for laying out the dashboard's Status column.
    pub fn max_label_width() -> usize {
        Self::ALL
            .iter()
            .map(|s| s.label().chars().count())
            .max()
            .unwrap_or(0)
    }

    /// Whether this status requires user attention — the agent is actively
    /// asking (permission request, elicitation), or the launch failed and the row is waiting to be
    /// dealt with — not just post-Stop idle.
    pub fn needs_attention(&self) -> bool {
        matches!(
            self,
            Self::WaitingForApproval | Self::WaitingForDecision | Self::FailedToStart
        )
    }

    /// Whether the session is doing work: the agent is mid-turn
    /// (`Active`/`Compacting`) or background work still counts as Task
    /// (`BackgroundActive`). User-idled tasks are presented as `Idle`. Drives the
    /// active-group sort, the keep-awake inhibitor, and the launcher's
    /// `active_since` gate — everywhere a "busy vs at-rest" split is needed.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Active | Self::Compacting | Self::BackgroundActive
        )
    }

    /// Whether the session is at rest **enough to be torn down and brought
    /// back during a server upgrade**. Explicit session restarts do not require
    /// an at-rest status.
    ///
    /// Deliberately not `!is_busy()`. That split only asks whether the agent is
    /// mid-turn, so `Starting` and both `Waiting*` states pass it while being
    /// exactly the ones a silent restart ruins — a launch cut off before it
    /// produced a session id, a permission prompt thrown away unanswered.
    ///
    pub fn is_restartable(&self) -> bool {
        matches!(self, Self::Idle | Self::Compacted)
    }
}

// =============================================================================
// Hook events
// =============================================================================

/// Normalized hook-event vocabulary the launcher acts on. The current shape
/// mirrors Claude Code's hook contract; other backends are responsible for
/// mapping their native events into these variants (or extending the enum
/// when they expose something genuinely new).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    SessionStart,
    PromptSubmit,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    PermissionRequest,
    Elicitation,
    ElicitationResult,
    Stop,
    StopFailure,
    PreCompact,
    PostCompact,
    /// The *session* moved; `dispatch_default` adopts the payload's `cwd`.
    /// Only a backend whose report means that subscribes (OpenCode's
    /// `session.updated`). Claude's event of this name fires for the Bash
    /// tool's `cd` and is deliberately not registered — its rows follow the
    /// transcript instead (`TranscriptStats::cwd`).
    CwdChanged,
    /// The session's model changed out of band — the user picked another one,
    /// or the agent fell back. Carries the new id on [`HookMessage::model`] and
    /// says nothing about what the session is *doing*. The default dispatcher
    /// adopts the model without changing status.
    ModelSwitch,
    /// An agent's current state and session facts, observed independently of
    /// lifecycle hooks (Antigravity's status-line command). The backend owns
    /// the snapshot's state vocabulary; the default dispatcher adopts facts.
    StatusUpdate,
}

impl HookEvent {
    pub const ALL: &'static [HookEvent] = &[
        Self::SessionStart,
        Self::PromptSubmit,
        Self::PreToolUse,
        Self::PostToolUse,
        Self::PostToolUseFailure,
        Self::PermissionRequest,
        Self::Elicitation,
        Self::ElicitationResult,
        Self::Stop,
        Self::StopFailure,
        Self::PreCompact,
        Self::PostCompact,
        Self::CwdChanged,
        Self::ModelSwitch,
        Self::StatusUpdate,
    ];

    pub fn as_kebab(&self) -> &'static str {
        match self {
            Self::SessionStart => "session-start",
            Self::PromptSubmit => "prompt-submit",
            Self::PreToolUse => "pre-tool-use",
            Self::PostToolUse => "post-tool-use",
            Self::PostToolUseFailure => "post-tool-use-failure",
            Self::PermissionRequest => "permission-request",
            Self::Elicitation => "elicitation",
            Self::ElicitationResult => "elicitation-result",
            Self::Stop => "stop",
            Self::StopFailure => "stop-failure",
            Self::PreCompact => "pre-compact",
            Self::PostCompact => "post-compact",
            Self::CwdChanged => "cwd-changed",
            Self::ModelSwitch => "model-switch",
            Self::StatusUpdate => "status-update",
        }
    }

    pub fn from_kebab(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|e| e.as_kebab() == s)
    }
}

impl Serialize for HookEvent {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_kebab())
    }
}

impl<'de> Deserialize<'de> for HookEvent {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        HookEvent::from_kebab(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown hook event: {s}")))
    }
}

// =============================================================================
// Hook message (hooks -> launcher)
// =============================================================================

#[derive(Debug, Serialize, Deserialize)]
/// One hook event, normalized out of whatever shape the agent sent.
///
/// The point of the type is that the launcher's dispatch never learns which
/// backend it is serving: every `parse_hook_payload` produces this, and only
/// the fields a given backend can actually fill are `Some`.
pub struct HookMessage {
    pub event: HookEvent,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    /// The title the agent itself has already settled on for this session, when
    /// its payload carries one. Stamped straight onto [`LauncherState::name`],
    /// so a backend that reports it needs no title store, no sqlite reader and
    /// no per-host overlay — the two mechanisms Claude and Codex each had to
    /// grow are simply absent for it.
    ///
    /// Carried on `HookMessage` rather than handled per-event because it is not
    /// an event: it rides *every* payload of the backends that have it, so the
    /// adoption belongs with the session id's, in
    /// `adopt_session_facts`.
    #[serde(default)]
    pub session_title: Option<String>,
    /// Context-window token total, when the agent puts it on the payload.
    ///
    /// The alternative to reading a transcript, and for some backends the *only*
    /// route: an agent whose sessions live in a database or an undocumented
    /// sidecar has nothing a transcript reader could fold, but can still say
    /// the number itself. Where both exist the transcript is usually richer
    /// (it is incremental and carries the first
    /// prompt too), so a backend should pick one source and say which — see
    /// `adopt_session_facts`.
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// Model id backing the current turn, when the payload carries it. Same
    /// argument as [`Self::context_tokens`], and they travel together because
    /// every agent that reports one reports the other.
    #[serde(default)]
    pub model: Option<String>,
    /// Reasoning effort reported by the agent, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Path to the current session's transcript on disk, if the agent
    /// exposes one in its hook payload. The launcher watches it to detect
    /// out-of-band signals (approval dismissed, assistant message appended,
    /// interrupt) without polling. None for agents that don't surface a path.
    #[serde(default)]
    pub transcript_path: Option<String>,
    /// Raw stdin JSON from the agent — kept so failure events
    /// (stop-failure, post-tool-use-failure) can surface the full payload
    /// verbatim.
    #[serde(default)]
    pub raw: Option<String>,
    /// What the payload itself proves about [`Self::session_id`]'s lineage, for
    /// a backend whose event stream is process-wide rather than per-session
    /// (opencode: one bus serves every session in the process, subagent
    /// children included; Grok: child sessions share the parent's hook socket).
    ///
    /// - `Some(true)` — the payload names a parent session: this event is a
    ///   **child** session's, and the row must ignore it.
    /// - `Some(false)` — the payload carries full session info with no parent:
    ///   proven **root**, the one id worth adopting.
    /// - `None` — the payload names a bare session id (or none) and proves
    ///   nothing either way.
    ///
    /// `None` for every backend whose hooks are already session-scoped. The
    /// launcher also reads it: a child must not steal the transcript watch
    /// (armed *before* dispatch), or its title lands on the parent row.
    #[serde(default)]
    pub session_is_child: Option<bool>,
}

// =============================================================================
// Launcher state file
// =============================================================================

/// Launcher-owned cleanup progress. Transport notifications cannot erase a
/// failed operation before the user has a chance to retry it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CleanupStatus {
    InProgress,
    Failed {
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// One session, as its launcher last wrote it — the record the whole dashboard
/// is a view of.
///
/// Its launcher is the **only** writer and rewrites the file atomically, so
/// killing the daemon, the dashboard, or a tunnel loses nothing: state lives
/// with the session. Deliberately has no `Default`; see `for_test` below for
/// why, and for what tests use instead.
pub struct LauncherState {
    /// Which backend produced this session. Per-session: a single dashboard
    /// can host sessions from multiple backends side by side and dispatches
    /// every backend-shaped operation through this field. Defaulted to
    /// Claude so state files written before the field existed still parse.
    #[serde(default)]
    pub agent: AgentKind,
    /// Resolved at launch, independent of later host setting changes.
    #[serde(
        default,
        skip_serializing_if = "crate::agents::codex::CodexMode::is_native"
    )]
    pub codex_mode: crate::agents::codex::CodexMode,
    /// App-server transport health; absent for native and older launchers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_connected: Option<bool>,
    /// This launcher can acknowledge cleanup through its private control socket.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codex_control: bool,
    pub launcher_pid: u32,
    pub session_id: Option<String>,
    pub window_id: Option<WindowId>,
    pub tab_id: Option<TabId>,
    pub cwd: String,
    pub status: SessionStatus,
    /// Commands still running after the turn. Only populated for Task rows;
    /// dashboards retain them when presenting a user-selected task as Idle.
    /// Older launchers omit this; an empty list cannot be toggled safely.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_commands: Vec<String>,
    pub last_tool: Option<String>,
    pub updated_at: u64,
    /// Timestamp of the most recent non-active → active transition. Reset to
    /// `None` the moment the session leaves Active/Compacting, so the dashboard
    /// can order the active group by when each session started working rather
    /// than by `updated_at`, which churns on every PreToolUse/PostToolUse.
    #[serde(default)]
    pub active_since: Option<u64>,
    #[serde(default)]
    pub last_prompt: Option<String>,
    #[serde(default)]
    pub child_pid: Option<u32>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// When the last error occurred, independent of later session activity.
    /// Older launchers omit this; readers can fall back to `updated_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<CleanupStatus>,
    /// Session ids this launcher has seen proven to be **subagent children** of
    /// another session ([`HookMessage::session_is_child`]), so later events
    /// naming one by bare id can be ignored. Only a backend whose event stream
    /// is process-wide (opencode) feeds this; empty for every other backend.
    /// Never pruned: a session accumulates a handful of these per subagent
    /// task, and a stale entry costs one `contains` miss.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_session_ids: Vec<String>,
    /// Transcript-derived facts the launcher folds and stamps so the dashboard
    /// (and, later, a remote server) reads only this file — never a transcript.
    /// Latest context-window token total.
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// Size of the context window those tokens sit in, when the agent persists
    /// one (Grok's `signals.json` `contextWindowTokens`). `None` from a backend
    /// that only reports a used count, and from any host too old to send the
    /// field. Skipped when empty so an old peer never sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Model id backing the latest turn (e.g. `claude-opus-4-8`, `gpt-5.5`).
    #[serde(default)]
    pub model: Option<String>,
    /// Latest reasoning effort reported by the agent. Older hosts omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Display name. Claude: the `/rename`, folded from its session file by the
    /// launcher (so it's persisted in the state file). Codex: the sqlite title,
    /// stamped in-memory by the per-host `LocalBackend` overlay as sessions are
    /// served (never written to the state file).
    #[serde(default)]
    pub name: Option<String>,
    /// First real user prompt — the auto-title fallback shown before a rename.
    #[serde(default)]
    pub first_prompt: Option<String>,
    /// Pool session name when this launcher runs inside a remote pty pool (the
    /// server passes it via `--pool-session`); `None` for local sessions. Unlike
    /// `host`, this *is* serialized — it rides the subscription so the client can
    /// attach a window to an already-running remote session (§8).
    #[serde(default)]
    pub pool_session: Option<String>,
    /// Opaque token the dashboard mints and threads onto a *local* launcher it
    /// spawns (`--launch-id`), echoed back here so the dashboard can bind the
    /// appearing row to the window it opened — local's analog of `pool_session`
    /// (§6). `None` for a hand-launched session (`captain-miao
    /// claude` run directly); such a launcher self-reports `window_id` instead
    /// and the resolver falls back to it.
    #[serde(default)]
    pub launch_id: Option<String>,
    /// The terminal *instance* the launcher ran in
    /// (`zellij:<session>` / `kitty:<socket|pid>`, from
    /// [`crate::terminal::current_terminal_identity`]), stamped unconditionally at
    /// startup when the env yields one. Namespaces `window_id`: the dashboard only
    /// drives a window whose terminal matches its own, since Kitty window ids and
    /// zellij pane ids overlap. `None` for a headless launch. Serialized (unlike
    /// `host`) so it reaches the dashboard off the state file / wire.
    #[serde(default)]
    pub terminal: Option<String>,
    /// `TERM` as the launcher process sees it — the terminfo the agent's TUI is
    /// actually rendering against. Stamped once at startup (a process's env
    /// doesn't change) and never updated.
    ///
    /// Worth its own field because for a **pooled** session this is neither
    /// guessable nor stable-looking: libshpool takes `TERM` from the attach
    /// header of the client that *creates* the session and injects it into the
    /// pty's environment there and only there, so the value is frozen at the
    /// first attach and every later window — a different emulator, a steal,
    /// a reattach after a reboot — inherits it. On top of that the host's own
    /// wrapper rewrites a `dumb`/empty/unknown-terminfo value to
    /// `xterm-256color` (`server_pool::POOL_SHELL`), so a session opened from
    /// Kitty onto a host without kitty's terminfo is running as
    /// `xterm-256color` and nothing said so. This field is what says so.
    ///
    /// `None` from a launcher with no `TERM` at all, and from any host too old
    /// to send the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminfo: Option<String>,
    /// Whether the agent's TUI occupies the terminal's **alternate screen**,
    /// resolved once at launch ([`crate::agent::AgentKind::uses_alt_screen`])
    /// and stamped for pooled sessions only. The attach guards use it as an
    /// older-daemon fallback to prime the alt-screen mode set
    /// ([`ReattachPrime`]). An older pool replays no bytes on reattach, so the
    /// `ESC[?1049h` the agent sent at startup never reaches a later window —
    /// which leaves that window on the primary screen while the agent repaints
    /// by cursor addressing, and every bottom-row scroll then leaks a stale
    /// line into the terminal's *native* scrollback (native scroll working at
    /// all is the tell: real alt-screen content can't be scrolled).
    ///
    /// A launch-time snapshot, deliberately conservative: an agent that
    /// switches modes mid-session (Grok's `/fullscreen` ↔ minimal) flips
    /// reality out from under this bit. Updated pool daemons restore modes
    /// from their own byte stream instead. `false` for non-pooled sessions, for
    /// agents not verified to use the alt screen, and from any host too old to
    /// send the field; skipped when false so an old peer never sees it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alt_screen: bool,
    /// Whether the agent pushed the **kitty keyboard protocol** at startup
    /// (what makes Shift+Enter reach it as more than a bare CR), resolved once
    /// at launch ([`crate::agent::AgentKind::uses_kitty_keyboard`]) in the
    /// same environment the agent reads. Grok checks `TERM` and is primed only
    /// in fullscreen; Codex pushes on the primary screen too, unless its env
    /// opt-out or VS Code/WSL workaround disables enhancements. The attaching
    /// process must use this recorded decision, never its own env. The agent
    /// recipe supplies the flags to restore ([`ReattachPrime`]).
    ///
    /// Pooled only, read by the same attach guards, with the same snapshot
    /// caveat. False from older launchers that did not record Codex's push:
    /// the fallback needs a restart to restore their keyboard enhancements.
    /// Updated pool daemons restore the observed keyboard stacks instead.
    /// Skipped when false so an old peer never sees it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kitty_keyboard: bool,
    /// Per-session flags (pinned / follow-up) as the **owning host**
    /// knows them, overlaid by the shared backend from its sidecar as sessions
    /// are served — never written by the launcher (single-writer rule). `None`
    /// means unavailable (raw launcher state, an older peer or a failed read).
    /// A backend says "cleared" with an all-false value so a reader can
    /// distinguish it from silence. Serialized so it rides the wire;
    /// part of `PartialEq`, so a flag change from another dashboard pushes a
    /// `Delta` like any other state change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<SessionFlags>,
    /// Whether a terminal is currently attached to this session's pool pty,
    /// overlaid by the server-core from libshpool's own session list. `None`
    /// when unknown (not a pool session, or the pool couldn't be queried).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached: Option<bool>,
    /// Which host this session lives on. Never serialized — the launcher and
    /// server don't know it; the dashboard stamps it during reload so per-row
    /// keying can disambiguate a remote pid from a local one. Defaults `local`.
    #[serde(skip)]
    pub host: HostId,
    /// The session runs on a backend the dashboard has stopped launching
    /// into, so it keeps working but should be restarted onto the current one.
    /// Stamped by the dashboard, like `host`; no launcher or server writes it.
    #[serde(skip)]
    pub needs_restart: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl LauncherState {
    /// A blank row for one backend, for tests that care about two or three
    /// fields and had to spell all two dozen to get them.
    ///
    /// It lives here rather than in a test module because the point is the
    /// *compiler error*: this struct has no `Default` on purpose — every field
    /// is a decision a real launcher makes — so a new field would otherwise
    /// break a dozen identical literals across every backend's test module, the
    /// launcher's own, and the dashboard's, which is exactly the tax that keeps
    /// people from adding the field. One literal, one fix.
    ///
    /// Gated on `any(test, feature = "test-support")` rather than plain
    /// `cfg(test)` so it survives compilation as a *dependency*: a `cfg(test)`
    /// item is invisible to the dashboard crate, which is where two of those
    /// literals lived precisely because they could not call this.
    pub fn for_test(agent: AgentKind, status: SessionStatus) -> Self {
        Self {
            agent,
            codex_mode: Default::default(),
            codex_connected: None,
            codex_control: false,
            launcher_pid: 0,
            session_id: None,
            child_session_ids: Vec::new(),
            window_id: None,
            tab_id: None,
            cwd: String::new(),
            status,
            background_commands: Vec::new(),
            last_tool: None,
            updated_at: 0,
            active_since: None,
            last_prompt: None,
            child_pid: None,
            last_error: None,
            last_error_at: None,
            cleanup: None,
            context_tokens: None,
            context_window: None,
            model: None,
            effort: None,
            name: None,
            first_prompt: None,
            pool_session: None,
            launch_id: None,
            terminal: None,
            terminfo: None,
            alt_screen: false,
            kitty_keyboard: false,
            flags: None,
            attached: None,
            host: HostId::local(),
            needs_restart: false,
        }
    }
}

/// Per-session flags a host owns on behalf of every dashboard watching it
/// (`docs/remote-sessions.md` §9). Persisted by the shared flag store in a sidecar
/// ([`session_flags_path`]), overlaid onto served rows, and updated by
/// backend flag writes and host-observed status transitions — so
/// pins and bells are the same for every dashboard attached to the host, and
/// work finishing without a connected dashboard still earns a follow-up.
///
/// This carried a third flag, `muted`, until it was dropped as unused. Both
/// directions of a version-mixed pair keep working: `#[serde(default)]` fills
/// it in for an old peer's frame that omits it, and serde drops the unknown
/// field from an old peer's frame that still sends it — the mute simply has no
/// effect anywhere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFlags {
    pub pinned: bool,
    pub follow_up: bool,
}

/// The opaque identifier for a session on its owning host — the **only** thing
/// that crosses the backend seam or the wire (`docs/remote-sessions.md` §3).
///
/// Minted by the owning backend; no caller above the seam may parse it. The
/// encoding it happens to carry (the launcher pid, which names the state file)
/// is an implementation detail of [`crate::backend::LocalBackend`], and the
/// server **re-resolves key → current pid from the live state file at signal
/// time** rather than trusting a pid a possibly-stale mirror sent. That's the
/// mis-kill fix: the old wire carried the agent pid, so a mirror lagging a
/// session's exit plus OS pid reuse could SIGTERM an unrelated process.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionKey(pub String);

impl SessionKey {
    /// The key for a session identified by its launcher pid — the state file's
    /// own name, so key → file is a direct lookup on the owning host.
    pub fn from_launcher_pid(pid: u32) -> Self {
        SessionKey(pid.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl LauncherState {
    /// Disconnected app-server clients can be restarted during an upgrade even
    /// though their last observation maps to Starting. The owning launcher must
    /// still acknowledge cleanup before the replacement resumes the saved thread.
    pub fn is_restartable(&self) -> bool {
        self.status.is_restartable()
            || (self.agent == AgentKind::Codex
                && self.codex_mode == crate::agents::codex::CodexMode::AppServer
                && self.codex_connected == Some(false)
                && self.codex_control)
    }

    /// The resolved mode stays visible while a host migrates existing sessions.
    pub fn agent_label(&self) -> &'static str {
        if self.agent == AgentKind::Codex {
            match self.codex_mode {
                crate::agents::codex::CodexMode::Native => "Codex (native)",
                crate::agents::codex::CodexMode::AppServer => "Codex (app-server)",
            }
        } else {
            self.agent.label()
        }
    }

    /// Transport health is additive on the wire; older dashboards can still
    /// decode the existing Starting status while a Codex TUI reconnects.
    pub fn status_label(&self) -> &'static str {
        if self.codex_connected == Some(false) {
            "Disconnected"
        } else {
            self.status.label()
        }
    }

    fn file_path(launcher_pid: u32) -> PathBuf {
        sessions_dir().join(format!("{launcher_pid}.json"))
    }

    /// This session's opaque [`SessionKey`] on its owning host.
    pub fn key(&self) -> SessionKey {
        SessionKey::from_launcher_pid(self.launcher_pid)
    }

    /// The binding **token** the dashboard keys this session's window by: its
    /// `pool_session` when it runs in a pty pool (the join key the attach
    /// window names), else the `launch_id` the dashboard minted for the local
    /// spawn. `None` for a hand-launched session, which self-reports its own
    /// `window_id` instead.
    ///
    /// The single accessor for a choice that used to be re-derived at four call
    /// sites (window resolution, binding GC, binding re-seed, launch bind).
    /// Keyed on *pooled-ness*, not on host: under pooled-localhost a local
    /// session is pooled too, and `pool_session` is then the right token.
    pub fn binding_token(&self) -> Option<&str> {
        self.pool_session.as_deref().or(self.launch_id.as_deref())
    }

    /// Record or clear an error together with its occurrence time.
    pub fn set_last_error(&mut self, error: Option<String>) {
        self.last_error_at = error.as_ref().map(|_| Self::now());
        self.last_error = error;
    }

    pub fn write(&self) -> Result<()> {
        tracing::debug!(
            target: "captain_miao::state",
            "write pid={} status={:?} active_since={:?} last_tool={:?}",
            self.launcher_pid,
            self.status,
            self.active_since,
            self.last_tool,
        );
        // Cap the free-text fields just before they hit disk so a pasted wall of
        // text in a prompt/title/error can't bloat every read/parse/push of the
        // state file. The in-memory copy keeps the full text (harmless).
        write_json_atomic(&Self::file_path(self.launcher_pid), &self.capped())
    }

    /// A clone with the unbounded text fields truncated to display-sized
    /// snippets. Titles are short by nature; prompts/errors get a generous bound
    /// that still defeats the pathological multi-KB paste.
    fn capped(&self) -> LauncherState {
        let cap = |o: &Option<String>, n: usize| o.as_deref().map(|s| snippet(s, n));
        LauncherState {
            last_prompt: cap(&self.last_prompt, 500),
            last_error: cap(&self.last_error, 1000),
            cleanup: self.cleanup.as_ref().map(|cleanup| match cleanup {
                CleanupStatus::Failed { message } => CleanupStatus::Failed {
                    message: snippet(message, 1000),
                },
                other => other.clone(),
            }),
            name: cap(&self.name, 120),
            first_prompt: cap(&self.first_prompt, 120),
            ..self.clone()
        }
    }

    pub fn remove(launcher_pid: u32) {
        let _ = std::fs::remove_file(Self::file_path(launcher_pid));
    }

    pub fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

/// Bell signaling — small sentinel files dropped into `sessions_dir()` by
/// `miao focus --window-id <id>` so external Kitty keybinds can ring
/// the bell on a session. The dashboard drains them on every reload via
/// `drain_bell_flag_pids()` and applies them as `follow_up = true`.
///
/// File naming: `bell-{launcher_pid}.flag`. The `.flag` extension keeps
/// these files invisible to `read_all_launcher_states` (which filters for
/// `*.json`) and avoids any collision with the `.tmp` files used during
/// atomic state writes.
fn bell_flag_path(launcher_pid: u32) -> PathBuf {
    sessions_dir().join(format!("bell-{launcher_pid}.flag"))
}

/// One entry of `window-bindings.json` — the dashboard's disk projection of which
/// local window shows which session (§6). `host == "local"` for
/// in-process sessions; `token` is the session's `launch_id` (local) or
/// `pool_session` (remote). See [`window_bindings_path`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowBinding {
    pub window_id: WindowId,
    pub host: String,
    pub launcher_pid: u32,
    pub token: String,
    /// Unique to the window opening that produced this binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_id: Option<String>,
    /// The terminal-instance identity of the dashboard that recorded this binding
    /// (from [`crate::terminal::current_terminal_identity`]). A binding is only
    /// resolved, validated, or pruned by a dashboard whose own identity matches;
    /// one from another terminal is inert (its window id belongs to a different,
    /// overlapping namespace) and is carried through rewrites untouched. `None`
    /// for a binding written without an identity.
    #[serde(default)]
    pub terminal: Option<String>,
}

/// Look up which launcher owns Kitty `window_id` via the dashboard's
/// `window-bindings.json` projection, then drop the bell sentinel for that pid.
/// No-op when no *local* session is bound to the window — pressing the keybind in
/// a non-agent window simply focuses the dashboard. (A window holding a remote
/// `ssh attach` resolves to a non-`local` host here; ringing its bell needs the
/// per-host RPC that remote focus/bell will add — §10.4 — so it's left
/// alone for now.) Reads the projection rather than scanning state files because
/// the launcher no longer self-reports `window_id` for dashboard-spawned sessions.
///
/// `terminal` is the focus process's own terminal-instance identity: only a
/// binding recorded by a dashboard in that same terminal is matched, since a
/// window id from another terminal names a different (overlapping) namespace's
/// window. A `None` identity matches only `None`-identity bindings.
pub fn write_bell_flag_for_window(window_id: &WindowId, terminal: Option<&str>) {
    let bindings: Vec<WindowBinding> = read_json(&window_bindings_path()).unwrap_or_default();
    let Some(pid) = bell_target_pid(&bindings, window_id, terminal) else {
        return;
    };
    let _ = std::fs::write(bell_flag_path(pid), b"");
}

/// The launcher pid whose bell to ring for `window_id` in terminal `terminal`:
/// the *local* binding whose window and terminal both match. Split from the IO so
/// the identity-scoped match is testable without disk. `None` when no such
/// binding exists — the keybind fired in a non-agent window, or the window
/// belongs to another terminal instance.
fn bell_target_pid(
    bindings: &[WindowBinding],
    window_id: &WindowId,
    terminal: Option<&str>,
) -> Option<u32> {
    bindings
        .iter()
        .find(|b| {
            b.host == "local" && b.terminal.as_deref() == terminal && &b.window_id == window_id
        })
        .map(|b| b.launcher_pid)
}

/// Pop every bell sentinel currently present, returning the launcher pids
/// they targeted. Files for dead pids are still cleaned up. Drains in one
/// pass so a burst of sentinels doesn't queue up redundant fs events.
pub fn drain_bell_flag_pids() -> Vec<u32> {
    let dir = sessions_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("bell-") else {
            continue;
        };
        let Some(pid_str) = rest.strip_suffix(".flag") else {
            continue;
        };
        let _ = std::fs::remove_file(&path);
        if let Ok(pid) = pid_str.parse::<u32>() {
            pids.push(pid);
        }
    }
    pids
}

/// One attach window reporting that its attach process has ended — the
/// event that replaces polling the terminal for "is that window still there?".
///
/// The dashboard binds a pooled session to the local window it opened, and the
/// binding can only be retired by learning the window died. Nothing pushes that:
/// the pooled session keeps running, so no state file moves and no host delta
/// fires, and neither Kitty nor zellij has a window-closed callback — which is
/// why detection used to be a periodic `snapshot()` of the whole window tree.
/// So the attach command is wrapped in a shell that reports its own exit
/// (`report_on_exit_argv`), and the report lands here as a sentinel in the
/// sessions dir — a directory the dashboard already watches, so the wake is
/// inotify/FSEvents rather than a clock.
///
/// The window closing SIGHUPs the wrapper, and an in-session shpool detach or a
/// dropped ssh ends the attach process on its own, so the same report covers
/// every way an attach can end. What it can't cover is the terminal emulator
/// being killed outright (no trap runs), which is why the periodic prune stays
/// as a backstop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetachReport {
    /// The host whose session this attach window was showing.
    pub host: String,
    /// The session's binding token — its `pool_session` name.
    pub token: String,
    /// Identifies this opening of the session. Older wrappers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_id: Option<String>,
    /// The attach command's exit status. `None` from a reporter that predates
    /// the field (or couldn't determine one), which reads as "unknown" and is
    /// treated as a clean end.
    #[serde(default)]
    pub status: Option<i32>,
    /// How many seconds the attach itself ran, measured by the wrapper around
    /// the attach command. The dashboard also knows how long the *binding*
    /// lived, but that is an `Instant` — CLOCK_MONOTONIC, which does not
    /// advance while the machine is suspended, so a laptop that slept through
    /// an eight-hour attach reports minutes. This is wall clock, from the one
    /// process that watched the attach start and finish, so it is what the
    /// refused-on-arrival test should read. `None` from a reporter that
    /// predates the field; the binding's age is the fallback.
    #[serde(default)]
    pub held_secs: Option<u64>,
}

/// `detach-{reporter pid}.flag`, in the sessions dir. The `.flag` extension
/// keeps it invisible to [`read_all_launcher_states`] (which reads `*.json`),
/// exactly like the bell sentinels; the pid only has to make the *name* unique
/// among concurrent reporters, since the identity that matters is in the body.
fn detach_report_path(dir: &Path, reporter_pid: u32) -> PathBuf {
    dir.join(format!("detach-{reporter_pid}.flag"))
}

/// Drop the sentinel for `(host, token)`. Best-effort by nature: the report is
/// a courtesy that makes the dashboard prompt, and the periodic prune is what
/// makes it *correct*, so a failure here costs latency and nothing else.
pub fn write_detach_report(
    host: &str,
    token: &str,
    attach_id: Option<String>,
    status: Option<i32>,
    held_secs: Option<u64>,
) {
    write_detach_report_in(&sessions_dir(), host, token, attach_id, status, held_secs);
}

/// [`write_detach_report`] against an explicit directory, so the round trip is
/// testable without redirecting the whole process's state dir.
fn write_detach_report_in(
    dir: &Path,
    host: &str,
    token: &str,
    attach_id: Option<String>,
    status: Option<i32>,
    held_secs: Option<u64>,
) {
    let _ = create_dir_all_private(dir);
    let path = detach_report_path(dir, std::process::id());
    let report = DetachReport {
        host: host.to_string(),
        token: token.to_string(),
        attach_id,
        status,
        held_secs,
    };
    if let Err(e) = write_json_atomic(&path, &report) {
        tracing::debug!("could not write detach report {}: {e}", path.display());
    }
}

/// Pop every detach report currently present. Drained in one pass like the bell
/// sentinels, so a burst (a host dropping five attach windows at once) costs one
/// readdir. An unparseable sentinel is still removed — it can only ever be a
/// torn write, and leaving it would make the dashboard re-read it forever.
pub fn drain_detach_reports() -> Vec<DetachReport> {
    drain_detach_reports_in(&sessions_dir())
}

fn drain_detach_reports_in(dir: &Path) -> Vec<DetachReport> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut reports = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_report = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("detach-") && n.ends_with(".flag"));
        if !is_report {
            continue;
        }
        let report: Option<DetachReport> = read_json(&path);
        let _ = std::fs::remove_file(&path);
        if let Some(report) = report {
            reports.push(report);
        }
    }
    reports
}

/// Every session on this machine, read fresh off the sessions dir. The
/// dashboard's whole input on a reload, and the server-core's answer to a
/// remote dashboard's `Snapshot`. An unreadable or unparseable file is skipped
/// rather than failing the sweep.
pub fn read_all_launcher_states() -> Vec<LauncherState> {
    read_launcher_states_in(&sessions_dir())
}

pub(crate) fn read_launcher_states_in(dir: &Path) -> Vec<LauncherState> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut states = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        // Skip (don't delete) on a parse error: a reader must never destroy
        // data across version skew (e.g. the historical `cwd: Option<String>`
        // → `String` change), which could wipe a live session's state file.
        // Removal requires a successful parse *and* a confirmed-dead pid below.
        let state: LauncherState = match serde_json::from_str(&content) {
            Ok(s) => s,
            Err(_) => continue,
        };

        if !is_process_alive(state.launcher_pid) {
            let _ = std::fs::remove_file(&path);
            continue;
        }

        states.push(state);
    }

    states.sort_by_key(|s| s.launcher_pid);
    states
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_commands_round_trip_and_retired_states_decode_as_idle() {
        let mut row = LauncherState::for_test(AgentKind::Claude, SessionStatus::BackgroundActive);
        row.background_commands = vec![
            "carver view --port 8011".into(),
            "r3 watch review_abc".into(),
        ];
        let value = serde_json::to_value(&row).unwrap();
        let restored: LauncherState = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(restored.background_commands, row.background_commands);
        for status in ["background_server", "review_pending"] {
            let mut legacy = value.clone();
            legacy["status"] = serde_json::json!(status);
            legacy
                .as_object_mut()
                .unwrap()
                .remove("background_commands");
            let restored: LauncherState = serde_json::from_value(legacy).unwrap();
            assert_eq!(restored.status, SessionStatus::Idle);
            assert!(restored.background_commands.is_empty());
            assert!(!restored.status.needs_attention());
            assert_eq!(serde_json::to_value(restored.status).unwrap(), "idle");
        }
    }

    #[test]
    fn proc_stat_distinguishes_exited_from_stopped_or_unknown() {
        for status in ["Z", "X", "x"] {
            assert!(proc_stat_has_exited(&format!(
                "42 (agent (with) spaces)) {status} 1 42"
            )));
        }
        for stat in [
            "42 (agent) R 1",
            "42 (agent) S 1",
            "42 (agent) T 1",
            "",
            "42 (agent)",
            "42",
        ] {
            assert!(!proc_stat_has_exited(stat));
        }
        assert!(!is_process_alive(0));
        assert!(!is_process_alive(u32::MAX));
    }

    #[test]
    fn session_scan_removes_zombies_without_reaping_them() {
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let mut child = Child(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let dir = std::env::temp_dir().join(format!("cm-zombie-{}-{pid}", std::process::id()));
        create_dir_all_private(&dir).unwrap();
        let path = dir.join(format!("{pid}.json"));
        let row = LauncherState {
            launcher_pid: pid,
            ..LauncherState::for_test(crate::agent::AgentKind::Codex, SessionStatus::Active)
        };
        write_json_atomic(&path, &row).unwrap();
        assert_eq!(read_launcher_states_in(&dir).len(), 1);

        child.0.kill().unwrap();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: this is our child, and waitid initializes the supplied buffer.
        // WNOWAIT leaves the exited child unreaped, as a terminal can do.
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, 0);
        let rows = read_launcher_states_in(&dir);
        let retained_file = path.exists();
        // The scan must not steal the process owner's wait status.
        assert!(child.0.wait().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            rows.is_empty(),
            "an exited launcher's active row survived the scan"
        );
        assert!(
            !retained_file,
            "the zombie launcher's state file was retained"
        );
        assert!(is_process_alive(std::process::id()));
    }

    #[test]
    fn codex_reattach_restores_input_on_the_primary_screen() {
        let state = LauncherState {
            pool_session: Some("cm-codex-7-1".into()),
            terminfo: Some("xterm-kitty".into()),
            kitty_keyboard: true,
            ..LauncherState::for_test(AgentKind::Codex, SessionStatus::Idle)
        };
        let prime = ReattachPrime::of(&state);
        let enter = prime.enter_sequence();
        assert_eq!(enter, b"\x1b[?1004h\x1b[?2004h\x1b[>4;0m\x1b[>5u");
        assert_eq!(
            prime.leave_sequence(),
            b"\x1b[<u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[?25h"
        );
        assert!(!prime.alt_screen, "Codex's main view is inline");
    }

    #[test]
    fn codex_without_keyboard_enhancement_still_restores_paste_and_focus() {
        let state = LauncherState::for_test(AgentKind::Codex, SessionStatus::Idle);
        let prime = ReattachPrime::of(&state);
        assert_eq!(prime.enter_sequence(), b"\x1b[?1004h\x1b[?2004h");
        assert_eq!(prime.leave_sequence(), b"\x1b[?2004l\x1b[?1004l\x1b[?25h");
    }

    #[test]
    fn grok_reattach_keeps_its_fullscreen_protocols() {
        let state = LauncherState {
            alt_screen: true,
            kitty_keyboard: true,
            ..LauncherState::for_test(AgentKind::Grok, SessionStatus::Idle)
        };
        let prime = ReattachPrime::of(&state);
        assert_eq!(
            prime.enter_sequence(),
            b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h\
              \x1b[?1004h\x1b[?2004h\x1b[>3u"
        );
        assert_eq!(
            prime.leave_sequence(),
            b"\x1b[<u\x1b[?2004l\x1b[?1004l\x1b[?1006l\x1b[?1015l\x1b[?1003l\
              \x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[?25h"
        );
    }

    #[test]
    fn an_unprimed_attach_emits_nothing() {
        // The server's create path uses Default: the agent sets its own modes.
        let create = ReattachPrime::default();
        assert!(create.enter_sequence().is_empty());
        assert!(create.leave_sequence().is_empty());
        for &agent in AgentKind::ALL {
            if agent == AgentKind::Codex {
                continue;
            }
            let state = LauncherState::for_test(agent, SessionStatus::Idle);
            assert_eq!(ReattachPrime::of(&state), create, "{agent:?}");
        }
    }

    #[test]
    #[cfg(feature = "pool-client")]
    fn pool_handoff_waits_only_for_a_retiring_client() {
        use shpool_protocol::SessionStatus;
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let exited = child.id();
        child.wait().unwrap();
        let live = std::process::id();
        let session = |pids: &[u32], disconnected: Option<i64>, status| {
            serde_json::from_value(serde_json::json!({
                "name": "pool", "status": status,
                "last_connected_at_unix_ms": 10, "last_disconnected_at_unix_ms": disconnected,
                "attachments": pids.iter().map(|pid| serde_json::json!({"pid": pid})).collect::<Vec<_>>(),
            })).unwrap()
        };
        for (force, pids, disconnected, expected_reads) in [
            (false, vec![exited], None, 3),
            (false, vec![live], None, 1),
            (true, vec![exited], None, 1),
            (false, vec![], None, 1),
            (false, vec![], Some(9), 1),
            (false, vec![], Some(11), 3),
            (false, vec![0], None, 1),
        ] {
            let mut reads = 0;
            let rows = list_pool_for_attach("pool", force, || {
                reads += 1;
                Ok(vec![if reads < 3 {
                    session(&pids, disconnected, SessionStatus::Attached)
                } else {
                    session(&[], Some(11), SessionStatus::Disconnected)
                }])
            })
            .unwrap();
            assert_eq!(reads, expected_reads);
            assert_eq!(
                matches!(rows[0].status, SessionStatus::Disconnected),
                expected_reads == 3
            );
        }
    }

    /// The attach-guard predicate: only a state file whose `pool_session`
    /// matches AND whose launcher pid is alive counts — a matching name on a
    /// dead launcher is exactly the resurrection case the guard exists for.
    #[test]
    fn find_live_pool_session_requires_matching_name_and_live_pid() {
        let mk = |pid: u32, pool: Option<&str>| LauncherState {
            launcher_pid: pid,
            pool_session: pool.map(str::to_string),
            ..LauncherState::for_test(crate::agent::AgentKind::Claude, SessionStatus::Idle)
        };
        let states = vec![
            mk(10, None),                  // local session, no pool name
            mk(20, Some("cm-claude-1-1")), // dead launcher (alive=false below)
            mk(30, Some("cm-codex-2-1")),  // live, different name
            mk(40, Some("cm-claude-1-1")), // live match
        ];
        let alive = |pid: u32| pid >= 30;
        let hit = find_live_pool_session(&states, "cm-claude-1-1", alive);
        assert_eq!(hit.map(|s| s.launcher_pid), Some(40));
        assert!(find_live_pool_session(&states, "cm-codex-9-9", alive).is_none());
        // Liveness is judged per matching state file, not globally.
        assert!(find_live_pool_session(&states, "cm-claude-1-1", |pid| pid == 20).is_some());
        // The name exists but only on dead launchers → no hit (resurrection).
        assert!(find_live_pool_session(&states, "cm-claude-1-1", |_| false).is_none());
    }

    /// Pool names are `cm-<agent>-<daemon-pid>-<seq>`. The daemon pid is the
    /// second-to-last component so a launcher can tell that its minting
    /// process is gone without asking the (already dead) pool.
    #[test]
    fn pool_session_daemon_pid_reads_the_minting_pid() {
        assert_eq!(pool_session_daemon_pid("cm-grok-3265089-1"), Some(3265089));
        assert_eq!(pool_session_daemon_pid("cm-claude-1-1"), Some(1));
        assert_eq!(pool_session_daemon_pid("cm-opencode-42-99"), Some(42));
        // Agent names today have no hyphen; rsplitn(3) still leaves the agent
        // as the remainder if one ever does.
        assert_eq!(pool_session_daemon_pid("cm-open-code-7-3"), Some(7));
        assert_eq!(pool_session_daemon_pid("cm-away"), None);
        assert_eq!(pool_session_daemon_pid("cm-1"), None);
        assert_eq!(pool_session_daemon_pid("cm-grok-abc-1"), None);
        assert_eq!(pool_session_daemon_pid("not-a-pool"), None);
        assert_eq!(pool_session_daemon_pid(""), None);
    }

    /// A pooled launcher should exit once the daemon that minted its name is
    /// gone — otherwise the row stays on the dashboard and attach refuses.
    #[test]
    fn minting_pool_daemon_is_gone_when_the_pid_dies_or_is_replaced() {
        let alive = |pid: u32| pid == 10 || pid == 20;
        // Minting daemon still running, pid file agrees (or is missing).
        assert!(!minting_pool_daemon_is_gone(10, alive, Some(10)));
        assert!(!minting_pool_daemon_is_gone(10, alive, None));
        // Minting pid is dead — the usual restart / crash.
        assert!(minting_pool_daemon_is_gone(99, alive, None));
        assert!(minting_pool_daemon_is_gone(99, alive, Some(10)));
        // Minting pid still looks alive, but a different live process is the
        // daemon (pid reused by something that is not the pool).
        assert!(minting_pool_daemon_is_gone(10, alive, Some(20)));
        // A stale pid file naming a dead process is not a replacement.
        assert!(!minting_pool_daemon_is_gone(10, alive, Some(99)));
    }

    /// `daemon stop` and a freshly started daemon both SIGTERM every launcher
    /// that still carries a pool name, and leave non-pool sessions alone.
    #[test]
    fn pooled_launcher_pids_skips_local_sessions() {
        let mk = |pid: u32, pool: Option<&str>| LauncherState {
            launcher_pid: pid,
            pool_session: pool.map(str::to_string),
            ..LauncherState::for_test(crate::agent::AgentKind::Claude, SessionStatus::Idle)
        };
        let pids = pooled_launcher_pids(&[
            mk(1, None),
            mk(2, Some("cm-grok-1-1")),
            mk(3, Some("cm-claude-1-2")),
        ]);
        assert_eq!(pids, vec![2, 3]);
    }

    #[test]
    fn error_timestamps_round_trip_and_old_records_still_decode() {
        let old = r#"{"launcher_pid":7,"cwd":"/work",
            "status":"idle","updated_at":42,"last_error":"Failed"}"#;
        let mut row: LauncherState = serde_json::from_str(old).unwrap();
        assert_eq!(row.last_error_at, None);
        row.last_error_at = Some(40);
        let restored: LauncherState =
            serde_json::from_value(serde_json::to_value(row.capped()).unwrap()).unwrap();
        assert_eq!(restored.last_error_at, Some(40));
        assert_eq!(restored.last_error.as_deref(), Some("Failed"));
    }

    /// `term` was added late, so it has to be additive in both directions: a
    /// state file (or wire frame) from a host that predates it must still
    /// decode, and an absent value must read as "unknown" rather than as a
    /// terminfo named "". The field is also skipped when empty, so an old peer
    /// never sees it at all.
    #[test]
    fn a_state_without_a_term_still_decodes() {
        let old = r#"{"agent":"claude","launcher_pid":7,"cwd":"/home/miao/p",
            "status":"idle","updated_at":0}"#;
        let s: LauncherState = serde_json::from_str(old).expect("old state decodes");
        assert_eq!(s.terminfo, None);
        assert_eq!(s.launcher_pid, 7);

        let encoded = serde_json::to_string(&s).expect("encodes");
        assert!(
            !encoded.contains("\"term\""),
            "an unknown term must not go on the wire at all: {encoded}"
        );
        let with_term = LauncherState {
            terminfo: Some("xterm-kitty".into()),
            ..s
        };
        let round: LauncherState =
            serde_json::from_str(&serde_json::to_string(&with_term).expect("encodes"))
                .expect("decodes");
        assert_eq!(round.terminfo.as_deref(), Some("xterm-kitty"));
    }

    /// `alt_screen` and `kitty_keyboard` are additive the same way: absent
    /// from an old writer they decode `false` (no priming — today's
    /// behavior), skipped when `false` so an old peer never sees them, and a
    /// `true` survives the round trip.
    #[test]
    fn cleanup_diagnostics_are_optional_tolerant_and_bounded() {
        let row = LauncherState::for_test(AgentKind::Codex, SessionStatus::Idle);
        let mut json = serde_json::to_value(&row).unwrap();
        assert!(json.get("cleanup").is_none());
        json["cleanup"] = serde_json::json!({"state":"future_cleanup_phase"});
        assert_eq!(
            serde_json::from_value::<LauncherState>(json)
                .unwrap()
                .cleanup,
            Some(CleanupStatus::Unknown)
        );
        let mut row = row;
        row.cleanup = Some(CleanupStatus::Failed {
            message: "error ".repeat(500),
        });
        let Some(CleanupStatus::Failed { message }) = row.capped().cleanup else {
            panic!("missing cleanup error")
        };
        assert!(message.len() <= 1003);
    }

    #[test]
    fn a_state_without_alt_screen_still_decodes() {
        let old = r#"{"agent":"grok","launcher_pid":7,"cwd":"/home/miao/p",
            "status":"idle","updated_at":0}"#;
        let s: LauncherState = serde_json::from_str(old).expect("old state decodes");
        assert!(!s.alt_screen, "an old writer must not imply a prime");
        assert!(!s.kitty_keyboard, "an old writer must not imply a push");
        let encoded = serde_json::to_string(&s).expect("encodes");
        assert!(
            !encoded.contains("alt_screen") && !encoded.contains("kitty_keyboard"),
            "a false must not go on the wire at all: {encoded}"
        );

        let on = LauncherState {
            alt_screen: true,
            kitty_keyboard: true,
            ..s
        };
        let round: LauncherState =
            serde_json::from_str(&serde_json::to_string(&on).expect("encodes")).expect("decodes");
        assert!(round.alt_screen);
        assert!(round.kitty_keyboard);
    }

    /// The detach sentinel is the whole event path's payload, so it has to
    /// survive the round trip and then *be gone* — a report read twice would
    /// retire a binding the user has since re-attached.
    #[test]
    fn detach_reports_round_trip_and_drain_once() {
        let dir = std::env::temp_dir().join(format!("cm-detach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            drain_detach_reports_in(&dir).is_empty(),
            "no dir, no reports"
        );
        write_detach_report_in(
            &dir,
            "box",
            "cm-claude-7-1",
            Some("first".into()),
            Some(0),
            Some(42),
        );
        assert_eq!(
            drain_detach_reports_in(&dir),
            vec![DetachReport {
                attach_id: Some("first".into()),
                host: "box".into(),
                token: "cm-claude-7-1".into(),
                status: Some(0),
                held_secs: Some(42),
            }]
        );
        assert!(drain_detach_reports_in(&dir).is_empty(), "drained once");

        // A torn write is removed rather than re-read forever, and doesn't take
        // a good sentinel down with it.
        std::fs::write(dir.join("detach-999999.flag"), b"{ truncated").unwrap();
        write_detach_report_in(&dir, "box", "cm-2", None, Some(255), Some(1));
        let drained = drain_detach_reports_in(&dir);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].token, "cm-2");
        assert!(drain_detach_reports_in(&dir).is_empty());

        // The sentinel must stay invisible to the state-file reader: it shares
        // the sessions dir with `{pid}.json`, and a `.flag` is not a session.
        write_detach_report_in(&dir, "box", "cm-3", None, None, None);
        let jsons = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
            .count();
        assert_eq!(jsons, 0);
    }

    /// State files carry the user's prompt text, so they must not be readable by
    /// other users on a shared machine — regardless of the ambient umask (the
    /// common 022 would otherwise yield 0755/0644).
    #[test]
    fn state_dirs_and_files_are_owner_only() {
        let root = std::env::temp_dir().join(format!("cm-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("a/b");
        create_dir_all_private(&nested).unwrap();

        // Every component create_dir_all_private made, not just the leaf.
        for d in [&root, &root.join("a"), &nested] {
            let mode = std::fs::metadata(d).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o077,
                0,
                "{} is group/other-accessible: {mode:o}",
                d.display()
            );
        }

        let f = nested.join("s.json");
        write_json_atomic(&f, &"prompt text").unwrap();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "state file is group/other-readable: {mode:o}"
        );
        // The `.tmp` staging file must not survive the rename.
        assert!(!f.with_extension("tmp").exists());

        // An overwrite of a pre-existing 0644 file (written by an older build)
        // is re-hardened, not left as-is.
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_json_atomic(&f, &"second write").unwrap();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "rewrite left it readable: {mode:o}");

        // A pre-existing world-readable dir is tightened in place.
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755)).unwrap();
        harden_dir(&nested);
        let mode = std::fs::metadata(&nested).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "harden_dir left it open: {mode:o}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snippet_passes_short_text_through_unchanged() {
        assert_eq!(snippet("hello", 120), "hello");
        // Exactly at the limit is not truncated.
        assert_eq!(snippet("abcde", 5), "abcde");
    }

    #[test]
    fn dashboard_window_id_round_trips_with_and_without_identity() {
        let wid = WindowId("42".into());
        // With an identity: `<identity>|<window-id>`, and parse recovers both.
        let s = format_dashboard_window_id(Some("zellij:work"), &wid);
        assert_eq!(s, "zellij:work|42");
        assert_eq!(
            parse_dashboard_window_id(&s),
            (Some("zellij:work".into()), wid.clone())
        );
        // Without one: a bare window id, parsed back with no identity.
        let s = format_dashboard_window_id(None, &wid);
        assert_eq!(s, "42");
        assert_eq!(parse_dashboard_window_id(&s), (None, wid.clone()));
        // An identity containing `|` still parses (split on the last one — the
        // window id never contains a `|`).
        assert_eq!(
            parse_dashboard_window_id("kitty:unix:/a|b|42"),
            (Some("kitty:unix:/a|b".into()), wid)
        );
    }

    #[test]
    fn bell_target_matches_only_same_terminal_local_binding() {
        let bind = |win: &str, host: &str, pid: u32, term: Option<&str>| WindowBinding {
            attach_id: None,
            window_id: WindowId(win.into()),
            host: host.into(),
            launcher_pid: pid,
            token: format!("t{pid}"),
            terminal: term.map(str::to_string),
        };
        // Same window id "3" under two different terminal instances plus a remote
        // row: only the local binding whose terminal matches the caller is rung.
        let bindings = vec![
            bind("3", "local", 10, Some("kitty:999")),
            bind("3", "local", 20, Some("zellij:work")),
            bind("3", "box", 30, Some("kitty:999")),
        ];
        assert_eq!(
            bell_target_pid(&bindings, &WindowId("3".into()), Some("kitty:999")),
            Some(10)
        );
        assert_eq!(
            bell_target_pid(&bindings, &WindowId("3".into()), Some("zellij:work")),
            Some(20)
        );
        // An identity the file doesn't carry (foreign focus process) rings nobody.
        assert_eq!(
            bell_target_pid(&bindings, &WindowId("3".into()), Some("kitty:other")),
            None
        );
        // A None-identity caller matches only None-identity bindings.
        assert_eq!(
            bell_target_pid(&bindings, &WindowId("3".into()), None),
            None
        );
    }

    #[test]
    fn background_task_is_busy_and_idle_is_at_rest() {
        // A short-term background task the agent is waiting on is genuine work:
        // busy (keeps the machine awake), green "Task".
        assert!(SessionStatus::BackgroundActive.is_busy());
        assert!(!SessionStatus::BackgroundActive.needs_attention());
        assert_eq!(SessionStatus::BackgroundActive.label(), "Task");
        // Idle is at rest (never keeps the machine awake). It draws
        // attention via the follow-up bell (armed on entry), not needs_attention.
        assert!(!SessionStatus::Idle.is_busy());
        assert!(!SessionStatus::Idle.needs_attention());
        assert_eq!(SessionStatus::Idle.label(), "Idle");
        assert!(SessionStatus::ALL.contains(&SessionStatus::Idle));
    }

    /// `is_restartable` is deliberately narrower than `!is_busy()`, and the
    /// gap on each side is the point. Server upgrades use it to avoid
    /// interrupting work; explicit restart commands accept any status.
    #[test]
    fn restartable_is_at_rest_without_being_the_inverse_of_busy() {
        use SessionStatus as S;
        // The agent has stopped and nothing it is waiting on is in flight —
        // including a parked server / review-watch, whose shells are not work
        // the restart would interrupt.
        for st in [S::Idle, S::Compacted] {
            assert!(st.is_restartable(), "{st:?} must be restartable");
        }
        // Starting, unknown activity and Waiting* pass `!is_busy()` but do
        // not establish that a restart is safe.
        for st in [
            S::Starting,
            S::Unknown,
            S::WaitingForApproval,
            S::WaitingForDecision,
        ] {
            assert!(!st.is_busy(), "{st:?} should not claim active work");
            assert!(!st.is_restartable(), "{st:?} must not be restartable");
        }
        for st in [
            S::Active,
            S::Compacting,
            S::BackgroundActive,
            S::FailedToStart,
        ] {
            assert!(!st.is_restartable(), "{st:?} must not be restartable");
        }
    }

    #[test]
    fn snippet_truncates_on_char_boundary_with_ellipsis() {
        assert_eq!(snippet("abcdef", 3), "abc…");
        // Multi-byte chars are counted by char, not byte, and never split.
        assert_eq!(snippet("héllo wörld", 5), "héllo…");
    }

    #[test]
    fn snippet_preserves_newlines_within_budget() {
        assert_eq!(snippet("a\nb\nc", 10), "a\nb\nc");
    }

    /// The ssh `ControlPath` overflowed macOS's ~104-byte `sockaddr_un` limit
    /// when nested under `runtime_dir` (the doubled `captain-miao-<uid>/
    /// captain-miao` on a ~49-char `/var/folders/...` $TMPDIR), so `ssh` failed
    /// with "path too long for Unix domain socket" and the host showed
    /// unreachable. Pin the control path short enough to survive that *plus*
    /// ssh's own ~17-char ControlMaster suffix, well under the 104 cap.
    #[test]
    fn ssh_control_path_fits_the_socket_limit() {
        // A deliberately long, realistic ssh target.
        let target = "deploy-user@build-box-42.internal.example.com";
        let path = ssh_control_path(target).to_string_lossy().into_owned();
        // 17 = ssh's ".<16 random chars>" ControlMaster suffix; 104 = macOS cap.
        assert!(
            path.len() + 17 < 104,
            "ControlPath too long ({} + 17 suffix): {path}",
            path.len()
        );
        // The forward socket (explicit path, no ssh suffix) must also fit.
        let fwd = remote_forward_sock("build-box-42.internal.example.com")
            .to_string_lossy()
            .into_owned();
        assert!(
            fwd.len() < 104,
            "forward socket too long ({}): {fwd}",
            fwd.len()
        );
    }

    /// Runtime files must never land back in `$TMPDIR`. macOS reaps that tree on
    /// a periodic sweep, and a launcher's hook socket removed from under a live
    /// session takes the session's whole status pipeline with it, silently: the
    /// listener stays bound to an unlinked inode, every hook fails to connect,
    /// and the dashboard row freezes at whatever it last said for as long as the
    /// session keeps running.
    ///
    /// Asserted on whichever branch this platform actually takes, so the macOS
    /// fallback — the one that broke — is covered where it is used, and the
    /// hook-socket path is checked against the same `sockaddr_un` cap as ssh's.
    #[test]
    fn runtime_files_never_live_in_the_reaped_temp_tree() {
        let dir = runtime_dir();
        match std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.is_empty())
        {
            Some(xdg) => assert_eq!(dir, PathBuf::from(xdg).join("captain-miao")),
            None => assert_eq!(dir, state_dir().join("run")),
        }
        // Test processes run with private roots under the temp tree (see
        // `test_isolation`), so the temp tree is only wrong when it was not
        // reached through one of those roots.
        let roots = ["XDG_RUNTIME_DIR", "XDG_STATE_HOME", "HOME"]
            .map(|var| std::env::var_os(var).map(PathBuf::from));
        assert!(
            !dir.starts_with(std::env::temp_dir())
                || roots.iter().flatten().any(|root| dir.starts_with(root)),
            "runtime dir is back under the OS temp tree: {}",
            dir.display()
        );
        // A launcher socket is `<runtime>/launchers/<pid>.sock`; it binds like
        // any other and is subject to the same cap.
        let sock = dir.join("launchers").join("4294967295.sock");
        assert!(
            sock.to_string_lossy().len() < 104,
            "launcher socket path too long ({}): {}",
            sock.to_string_lossy().len(),
            sock.display()
        );
    }

    /// Owner-only for the dir *and* the file, including when overwriting one
    /// left 0644 by an older build — `.mode()` applies only on create, so the
    /// explicit re-chmod is the half that is easy to drop.
    #[test]
    fn write_private_is_owner_only_even_over_a_loose_file() {
        let dir = std::env::temp_dir().join(format!("cm-wp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("attach-config-s1.toml");

        write_private(&path, "forward_env = [\"A\"]\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "forward_env = [\"A\"]\n"
        );
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, "forward_env = []\n").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
