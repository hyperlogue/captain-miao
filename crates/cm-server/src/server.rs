//! `captain-miao daemon` — the single per-host daemon a *remote* dashboard
//! connects to over ssh (and a local one could connect to directly). One
//! persistent, self-daemonizing process that:
//!
//!   - **hosts the pty pool** (the libshpool daemon, on a dedicated thread — with
//!     the `pty-pool` feature), so pooled sessions survive ssh disconnects; and
//!   - wraps a [`LocalBackend`] (the server-core) and **answers the
//!     [`crate::protocol`]**: a live session subscription (`Snapshot` then
//!     `Delta`/`Removed`, driven by the `sessions/` notify watch) plus
//!     request/response for `ListResumable`/`KillSession`/`OpenSession` and the
//!     host-fs queries the remote picker needs.
//!
//! **Lifetime.** A singleton per host (`server.pid`). `daemon ensure`
//! self-daemonizes (double-fork + setsid) so it detaches from the ssh session
//! that started it and survives disconnects — the ssh tunnel is a separate,
//! disposable `ssh -N -L` child (see `backend::setup_ssh`). Idempotent: a second
//! `ensure` against a live daemon just prints the socket path and exits. It
//! **auto-exits when idle** (no pool sessions and no connected clients for a
//! grace window), and `daemon stop` SIGTERMs it (killing the pool + all its
//! sessions). See `docs/remote-sessions.md` §8/§10.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::sync::broadcast;

use crate::backend::{LocalBackend, OpenSpec};
use crate::protocol::{
    ClientFrame, PROTOCOL_MIN, PROTOCOL_VERSION, ServerFrame, protocol_compatible, read_frame,
    write_frame,
};
use crate::state::{self, LauncherState, SessionKey};
use cm_core::agent::AgentKind;
use cm_core::vitals::{HostVitals, VitalsSampler};

fn codex_config_reply(
    req_id: u64,
    result: Result<cm_core::agents::codex::CodexConfig>,
) -> ServerFrame {
    match result {
        Ok(config) => ServerFrame::CodexConfig {
            req_id,
            config: Some(config.canonical(&cm_core::paths::host_home())),
            error: None,
        },
        Err(error) => ServerFrame::CodexConfig {
            req_id,
            config: None,
            error: Some(error.to_string()),
        },
    }
}

// =============================================================================
// Timings
// =============================================================================

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Auto-exit after this long with no pool sessions and no connected clients.
const IDLE_GRACE: Duration = Duration::from_secs(300);
/// How often the idle watchdog samples liveness.
const IDLE_CHECK: Duration = Duration::from_secs(30);
/// How often the daemon checks that its control socket still exists on disk.
/// One stat, so a reconnect need not wait long for an accidental unlink to heal.
const SOCKET_CHECK: Duration = Duration::from_secs(5);
/// Pause after a failed `accept` so a persistent fd exhaustion can't spin the
/// serve loop hot while it drains.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(200);
/// How long a utilisation reading answers for. Shorter than the client's poll
/// interval on purpose: one dashboard therefore gets a genuinely fresh probe
/// every time it asks, while *several* watching the same host collapse onto one
/// reading instead of one probe each.
const VITALS_CACHE: Duration = Duration::from_secs(10);
/// The gap between the two readings taken when the sampler has no usable
/// previous one (the first poll, or the first after a long quiet spell). This
/// usually lets counters advance, but the OS may return cached or unavailable
/// counters again. Priming is best effort; do not keep a reply waiting for CPU.
const VITALS_PRIME_GAP: Duration = Duration::from_millis(200);

// =============================================================================
// The daemon: ensure, run, stop, status
// =============================================================================

/// Build the `Opened` reply for an `OpenSession` request. With the `pty-pool`
/// feature, starts the launcher in this host's pool and returns its session
/// name; without it, declines cleanly. May spawn/await child processes, so call
/// it under `block_in_place`.
fn open_session_reply(req_id: u64, spec: OpenSpec) -> ServerFrame {
    #[cfg(feature = "pty-pool")]
    match crate::server_pool::open_in_pool(&spec) {
        Ok(session_name) => ServerFrame::Opened {
            req_id,
            session_name: Some(session_name),
            error: None,
        },
        Err(e) => ServerFrame::Opened {
            req_id,
            session_name: None,
            error: Some(e.to_string()),
        },
    }
    #[cfg(not(feature = "pty-pool"))]
    {
        let _ = spec;
        ServerFrame::Opened {
            req_id,
            session_name: None,
            error: Some("server built without pty-pool support".into()),
        }
    }
}

/// Synchronous entry for `captain-miao daemon <action>`, dispatched from `main`
/// *before* the tokio runtime exists — the daemonize double-fork must precede
/// any thread. `ensure` daemonizes then builds a runtime and serves forever; the
/// others are quick synchronous management calls.
pub(crate) fn dispatch(action: crate::DaemonAction) -> Result<()> {
    use crate::DaemonAction::*;
    match action {
        PrintPath => {
            println!("{}", state::server_sock_path().display());
            Ok(())
        }
        Status => status(),
        Stop { force } => stop(force),
        Ensure => ensure(),
    }
}

/// The pid of a live daemon, if one is running (a fresh, alive `server.pid`).
fn running_pid() -> Option<u32> {
    std::fs::read_to_string(state::server_pid_path())
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&pid| state::is_process_alive(pid))
}

/// Where the detached daemon's stdout/stderr land (it has no terminal).
fn daemon_log_path() -> PathBuf {
    state::state_dir().join("logs").join("daemon.log")
}

/// Start an absent daemon, or wait for the lock holder to become reachable.
/// A failed connection never authorizes killing the process hosting the PTYs.
fn ensure() -> Result<()> {
    let socket = state::server_sock_path();
    for path in [&socket, &state::pool_socket_path()] {
        std::os::unix::net::SocketAddr::from_pathname(path)
            .with_context(|| format!("daemon socket path is too long: {}", path.display()))?;
    }
    state::create_dir_all_private(&state::daemon_dir())
        .context("create private daemon socket directory")?;

    let deadline = Instant::now() + DAEMON_READY_GRACE;
    loop {
        // Recheck the lock while waiting: a daemon may exit naturally, in
        // which case starting a replacement is safe. Permission/I/O errors
        // are errors, not evidence that another process holds the lock.
        if let Some(lock) = acquire_singleton_lock()? {
            println!("{}", socket.display());
            std::io::stdout().flush()?;
            return run_daemon(lock);
        }
        if let Some(pid) = running_pid()
            && (crate::daemon_compat::sockets_belong_to(&state::daemon_dir(), pid)
                || crate::daemon_compat::link_sockets(pid)?)
        {
            println!("{}", socket.display());
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "daemon holds the singleton lock but its sockets are unavailable at {}; \
                 leaving the daemon and its sessions running. Retry after it recovers, or \
                 explicitly run `miao-server daemon stop` (add --force only to end live sessions)",
                state::daemon_dir().display()
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Cover a complete socket-check interval plus scheduling margin. Expiry
/// reports an unavailable daemon; it never escalates to a signal.
const DAEMON_READY_GRACE: Duration = Duration::from_secs(SOCKET_CHECK.as_secs() + 2);

/// Daemonize with the singleton lock held through the entire process lifetime.
fn run_daemon(lock: std::fs::File) -> Result<()> {
    // Detach from the ssh session so the daemon survives its disconnect. Returns
    // only in the final grandchild; the parent (which the ssh command awaits) and
    // the intermediate both `exit(0)` inside here. MUST precede any thread.
    daemonize(&daemon_log_path())?;

    // --- From here we are the detached daemon (holding `lock`). ---
    // With the pty pool, libshpool installs the *global* tracing subscriber on
    // its own thread (`start_pool_thread`); a second `set_global` would panic and
    // kill the pool thread, so we must NOT install one here. libshpool's
    // subscriber captures our events too, and stdio is redirected to `daemon.log`.
    // Without the pool there's no libshpool, so set ours up (honors debug mode).
    #[cfg(not(feature = "pty-pool"))]
    crate::init_tracing("daemon");
    state::ensure_sessions_dir()?;
    std::fs::write(state::server_pid_path(), std::process::id().to_string())
        .with_context(|| format!("write {}", state::server_pid_path().display()))?;

    // Host the pty pool on a dedicated thread (blocking libshpool daemon) and
    // wait for its socket before serving, since `open_in_pool` needs it. Started
    // while the process is otherwise idle (no tokio yet), so libshpool's own
    // startup is effectively serialized.
    #[cfg(feature = "pty-pool")]
    start_pool_thread();

    // The pool lives in *this* process, so a daemon only now starting hosts
    // none. Any launcher still carrying a `pool_session` belongs to a previous
    // incarnation — unattachable, names carry that daemon's pid — and must
    // not sit around looking like a row the dashboard can attach to. The
    // launchers also watch the minting pid themselves; this is the backstop
    // for a SIGKILL / libshpool `_exit` that never ran `stop`.
    reap_previous_pool_launchers();

    // Build the runtime and serve until SIGTERM / idle-exit. `lock` stays bound
    // across the whole run so the flock is held until the daemon actually exits.
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve());
    drop(lock);
    result
}

/// Acquire the exclusive singleton lock — a non-blocking `flock` on the pid file.
/// Returns the held `File` on success, or `None` if another daemon already holds
/// it. The lock is associated with the open file description, so it survives the
/// daemonize forks (the grandchild inherits the fd) and releases when the returned
/// handle finally drops (a clean daemon exit) or the process dies.
fn acquire_singleton_lock() -> Result<Option<std::fs::File>> {
    let path = state::server_pid_path();
    state::create_dir_all_private(&state::state_dir())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        // Never truncate or replace this inode: the flock is held on it.
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open daemon lock {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error).context("acquire daemon singleton lock")
    }
}

/// Sessions hosted in *this daemon's pty pool* (those carrying a `pool_session`),
/// as opposed to unrelated non-pool launchers a user may also run on the host.
/// This — not the full `list_sessions()` — is what `stop` kills and what the idle
/// watchdog waits on, so a stray local session neither blocks `stop` nor pins the
/// daemon awake forever. Reads the raw state files (not through a `LocalBackend`):
/// only `pool_session` matters here, and a throwaway backend would re-run the
/// Codex title overlay (a fresh cache = an sqlite read) on every watchdog tick.
fn pool_session_count() -> usize {
    state::read_all_launcher_states()
        .iter()
        .filter(|s| s.pool_session.is_some())
        .count()
}

/// Detach the current (single-threaded) process from its controlling ssh
/// session: double-fork + `setsid` so it's reparented to init and immune to the
/// channel's SIGHUP, `chdir` to `/`, and redirect stdio to `log` (so the
/// `ssh … ensure` command sees EOF and returns). Returns only in the final
/// grandchild — the original and intermediate processes `exit(0)`. **MUST run
/// before any thread is spawned** (fork in a threaded process is unsafe).
fn daemonize(log: &Path) -> Result<()> {
    // First fork: the parent (the ssh command) returns; the child continues.
    match unsafe { libc::fork() } {
        -1 => bail!("fork failed: {}", std::io::Error::last_os_error()),
        0 => {}                     // child
        _ => std::process::exit(0), // parent
    }
    // New session → detached from the ssh channel's session and process group.
    if unsafe { libc::setsid() } == -1 {
        bail!("setsid failed: {}", std::io::Error::last_os_error());
    }
    // Second fork so the daemon can never re-acquire a controlling terminal.
    match unsafe { libc::fork() } {
        -1 => bail!("fork failed: {}", std::io::Error::last_os_error()),
        0 => {}                     // grandchild — the daemon
        _ => std::process::exit(0), // intermediate
    }
    unsafe { libc::chdir(c"/".as_ptr()) };
    redirect_stdio(log)
}

/// Point stdin at `/dev/null` and stdout/stderr at `log`. dup2 copies onto fds
/// 0/1/2, so the temporary `File`s can drop (their fds close) while 0/1/2 keep
/// referring to the underlying files.
fn redirect_stdio(log: &Path) -> Result<()> {
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let devnull = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("open daemon log {}", log.display()))?;
    unsafe {
        libc::dup2(devnull.as_raw_fd(), libc::STDIN_FILENO);
        libc::dup2(out.as_raw_fd(), libc::STDOUT_FILENO);
        libc::dup2(out.as_raw_fd(), libc::STDERR_FILENO);
    }
    Ok(())
}

/// Start the libshpool pool daemon on a dedicated thread and wait (bounded) for
/// its socket to bind. The thread blocks in libshpool forever; we never enable
/// libshpool's own daemonize, so it doesn't fork — running it alongside tokio is
/// sound (shpool's daemon is itself multi-threaded).
#[cfg(feature = "pty-pool")]
fn start_pool_thread() {
    // The pool lives in *this* process, so a daemon only now starting hosts no
    // sessions — every session reservation left by a previous incarnation is
    // unredeemable (names carry the minting daemon's pid, so nothing will ever
    // attach to them again). Inert, but drop them rather than let them pile up.
    crate::server_pool::prune_pending();
    if let Err(e) = std::thread::Builder::new()
        .name("pty-pool".into())
        .spawn(|| {
            if let Err(e) = crate::pty_pool::run_daemon() {
                tracing::error!("pty-pool daemon exited: {e}");
            }
        })
    {
        tracing::error!("failed to spawn pty-pool thread: {e}");
        return;
    }
    for _ in 0..50 {
        if crate::pty_pool::daemon_is_live() {
            tracing::info!("pty pool socket is live");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::warn!("pty pool socket did not bind in ~5s; open_session will retry");
}

/// SIGTERM every live pooled launcher. Returns how many were signalled.
///
/// The daemon *is* the pool, so anyone still wearing a `pool_session` after
/// this process starts — or after it is asked to stop — is leftover. The
/// launcher catches SIGTERM, kills its agent, and removes its state file.
fn signal_pool_launchers() -> usize {
    let pids = state::pooled_launcher_pids(&state::read_all_launcher_states());
    for pid in &pids {
        unsafe { libc::kill(*pid as i32, libc::SIGTERM) };
    }
    pids.len()
}

/// Reap pooled launchers left by a previous daemon. Called at startup, before
/// this process has minted any names of its own, so every `pool_session` we
/// can see is foreign.
fn reap_previous_pool_launchers() {
    let n = signal_pool_launchers();
    if n > 0 {
        tracing::warn!(
            "signalled {n} pooled launcher(s) left by a previous daemon; \
             their pool names are unattachable in this process"
        );
    }
}

/// `daemon status`: report whether a daemon is running, its socket, and how many
/// pool sessions it holds (read straight from the state files — no round-trip).
fn status() -> Result<()> {
    let sock = state::server_sock_path();
    match running_pid() {
        Some(pid) => {
            println!("daemon:   running (pid {pid})");
            println!("socket:   {}", sock.display());
            println!("sessions: {} (pool)", pool_session_count());
        }
        None => println!("daemon:   not running"),
    }
    Ok(())
}

/// `daemon stop`: SIGTERM the running daemon and **wait for the host to be
/// quiet again**. Since the daemon *is* the pool, this kills every *pooled*
/// session on the host — so it's guarded unless `--force` when pool sessions
/// are live.
///
/// The wait is the contract, not politeness. Sending the signal takes
/// microseconds; the consequences take a beat — the daemon has to reach its
/// SIGTERM arm and exit, only then do the pty masters close, only then does
/// each pooled launcher take the SIGHUP that makes it clean up its state file.
/// A `stop` that returned on the *signal* therefore handed its caller a host
/// that still had a live daemon on the old inode and a full set of live
/// sessions, and both callers are hurt by that: the hosts-panel upgrade
/// publishes the new binary straight after (see `upgrade_script`, whose whole
/// ordering argument assumes the daemon is gone by then), and the dashboard
/// reconnects and resumes what it believes the stop ended — resuming, in that
/// window, sessions that are still running, which is how one upgrade left the
/// table holding two rows per session.
///
/// Two waits rather than one, because they are two different facts: the daemon
/// is gone, then the pool it owned is gone. Neither is inferable from the
/// other, and it is the second one the callers actually depend on.
fn stop(force: bool) -> Result<()> {
    let Some(pid) = running_pid() else {
        println!("daemon: not running");
        return Ok(());
    };
    let n = pool_session_count();
    if n > 0 && !force {
        bail!(
            "daemon has {n} live pool session(s); stopping it kills them all. Re-run with --force."
        );
    }
    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
        bail!(
            "failed to signal daemon pid {pid}: {}",
            std::io::Error::last_os_error()
        );
    }
    // A daemon that will not take SIGTERM is escalated rather than reported:
    // the caller has already accepted losing every session on this host, and
    // leaving a half-stopped daemon holding the singleton lock is worse than
    // the SIGKILL — nothing else can start in its place.
    if !wait_until(STOP_GRACE, || !state::is_process_alive(pid)) {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        if !wait_until(STOP_GRACE, || !state::is_process_alive(pid)) {
            bail!("daemon pid {pid} did not exit after SIGTERM and SIGKILL");
        }
    }
    // The launchers die of the pty hangup the daemon's exit causes, so this is
    // a wait on a consequence and not on anything we signalled. Anything still
    // standing at the deadline missed that hangup, so it is signalled directly
    // — the promise `--force` made was that stopping the daemon takes the pool
    // with it, and a launcher that outlived it makes that promise false.
    if !wait_until(STOP_GRACE, || pool_session_count() == 0) {
        signal_pool_launchers();
        if !wait_until(STOP_GRACE, || pool_session_count() == 0) {
            bail!(
                "daemon (pid {pid}) stopped but {} pool session(s) are still running",
                pool_session_count()
            );
        }
    }
    println!("daemon (pid {pid}) stopped");
    Ok(())
}

/// Poll `done` until it holds or `grace` runs out; returns whether it held.
/// Sleeps between polls rather than blocking on anything, because neither thing
/// waited for here is a child of this process — the daemon was daemonized away
/// from whoever calls `stop`, and the pooled launchers were the daemon's.
fn wait_until(grace: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(STOP_POLL);
    }
}

/// How long [`stop`] waits for each of its two facts before escalating.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Poll interval inside that wait. Short enough that the common case — a daemon
/// that exits promptly — costs one interval rather than a visible pause on an
/// upgrade the user is watching.
const STOP_POLL: Duration = Duration::from_millis(50);

/// The one wake channel every subscribed connection's diff loop listens on.
///
/// A `static` rather than a local of [`serve`] because the pool thread starts
/// *before* the runtime does and its hooks are a writer (`pty_pool::PoolHooks`)
/// — an attach or a detach is a change no filesystem event announces. Building
/// the channel needs no runtime, and `send` from a non-async thread is
/// non-blocking, so a hook can wake the loop directly.
static CHANGES: LazyLock<broadcast::Sender<()>> = LazyLock::new(|| broadcast::channel::<()>(64).0);

/// Wake every subscribed connection to re-read and diff. Cheap to over-call:
/// `push_changes` sends only what actually differs from what that connection
/// last saw, so a wake with nothing behind it costs one read and pushes
/// nothing. The daemon itself also listens, so flags advance without clients.
///
/// The pool hooks are the only caller, so without them the notify watch is once
/// again the only writer and this has nothing to do.
#[cfg(feature = "pty-pool")]
pub(crate) fn wake_subscribers() {
    let _ = CHANGES.send(());
}

// =============================================================================
// Serving one connection
// =============================================================================

/// The async server core: bind the control socket, watch `sessions/`, and serve
/// connections until SIGTERM or idle-exit. Assumes the singleton check + pid file
/// + (with pty-pool) the pool thread are already set up by `ensure`.
async fn serve() -> Result<()> {
    let sock_path = state::server_sock_path();
    let mut listener = bind_control_socket(&sock_path)?;

    // One notify watch on `sessions/`, fanned out to every subscriber via the
    // wake channel — each connection diffs the change against what it last sent
    // (so late joiners stay correct after their own snapshot).
    let changes_tx = CHANGES.clone();
    let mut host_changes = changes_tx.subscribe();
    let _watcher = start_sessions_watcher(changes_tx.clone()).context("watch sessions dir")?;

    // The daemon is the host's server-core: on top of the reads it owns the
    // per-session flags sidecar and overlays the pool's live attached bit, so
    // every dashboard watching this host agrees about both.
    let retry_tx = changes_tx.clone();
    let backend = Arc::new(build_server_core().with_change_notifier(move || {
        let _ = retry_tx.send(());
    }));
    // Seed once for the host, never once per client: reconnecting an Idle row
    // must retain the completion the daemon observed while clients were away.
    backend.refresh_session_flags();
    // Warm once per daemon, without delaying readiness or installing a timer.
    let inventory = backend.resume_inventory();
    let resume_limit = cm_core::config::get().launcher.resume_list_limit;
    tokio::task::spawn_blocking(move || inventory.refresh(resume_limit, true));
    // One probe for the whole daemon; see [`VitalsProbe`]. A tokio mutex because
    // a cold probe holds it across a short sleep.
    let vitals = Arc::new(tokio::sync::Mutex::new(VitalsProbe::new()));
    let host = host_label();
    // Count of live protocol connections; feeds the idle-exit check below.
    let conns = Arc::new(AtomicUsize::new(0));

    tracing::info!("daemon listening on {} (host {host})", sock_path.display());

    // SIGTERM → clean shutdown. Since the process *is* the pool, exiting tears
    // down every pooled session with it (`daemon stop`'s contract).
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("install SIGTERM handler")?;

    // The idle-exit check runs in *this* task (not a separate one) so an accept
    // and an idle tick can't diverge; `biased` polls the accept arm first, so a
    // connection already in the queue always wins over a same-instant idle tick
    // (the residual sub-tick race is self-healed by the client's idempotent
    // `daemon ensure` + reconnect).
    let mut idle_tick = tokio::time::interval(IDLE_CHECK);
    let mut idle_since: Option<Instant> = None;
    let mut socket_tick = tokio::time::interval(SOCKET_CHECK);

    loop {
        tokio::select! {
            biased;
            accepted = listener.accept() => {
                // An accept error must NEVER propagate: this process *is* the
                // pool, so returning here would tear down every session on the
                // host over one transient EMFILE/ECONNABORTED. Log, pause a beat
                // (so a persistent fd exhaustion doesn't spin the loop hot), and
                // keep serving.
                let (stream, _) = match accepted {
                    Ok(a) => a,
                    Err(e) => {
                        tracing::warn!("accept failed ({e}); continuing to serve");
                        tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                        continue;
                    }
                };
                let backend = backend.clone();
                let vitals = vitals.clone();
                let changes = changes_tx.subscribe();
                let host = host.clone();
                // Panic-safe connection count: the guard decrements on drop, so a
                // panic inside handle_conn can't leak the count (which would pin
                // the daemon awake forever).
                let guard = ConnGuard::new(conns.clone());
                tokio::spawn(async move {
                    let _guard = guard;
                    if let Err(e) =
                        handle_conn(stream, backend, vitals, changes, host).await
                    {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
            _ = sigterm.recv() => {
                tracing::info!("SIGTERM received; daemon shutting down");
                // Best-effort: libshpool installs its own SIGTERM handler that
                // `_exit`s, so this arm may never run. Launchers also watch
                // the minting pid, and the next `ensure` reaps leftovers.
                signal_pool_launchers();
                return Ok(());
            }
            _ = socket_tick.tick() => {
                // Retry a failed flags write even if the finished session never
                // changes again. Normal transitions use the watcher below.
                backend.refresh_session_flags();
                if let Some(fresh) = rebind_if_socket_vanished(&sock_path) {
                    listener = fresh;
                }
            }
            _ = host_changes.recv() => {
                backend.refresh_session_flags();
            }
            _ = idle_tick.tick() => {
                // Idle = no connected clients and no *pool* sessions (unrelated
                // local launchers don't count — see `pool_session_count`).
                let busy = conns.load(Ordering::SeqCst) > 0 || pool_session_count() > 0;
                if busy {
                    idle_since = None;
                } else if idle_since.get_or_insert_with(Instant::now).elapsed() >= IDLE_GRACE {
                    tracing::info!("idle {IDLE_GRACE:?} with no pool sessions or clients; exiting");
                    return Ok(());
                }
            }
        }
    }
}

// =============================================================================
// Host vitals
// =============================================================================

/// The host's utilisation, sampled on demand and held for [`VITALS_CACHE`].
///
/// Daemon-wide rather than per-connection — the deliberate exception to the
/// "the server keeps zero cross-connection state" rule the session diff follows.
/// A sample is a fact about the *host*, not about a client, so sharing it can't
/// make two dashboards disagree; and sharing is the whole point, since it is
/// what keeps N watchers to one probe. It also gives the CPU percentage a
/// sensible window: consecutive polls difference against each other rather than
/// each connection starting cold.
struct VitalsProbe {
    sampler: VitalsSampler,
    last: Option<(Instant, HostVitals)>,
}

impl VitalsProbe {
    fn new() -> Self {
        Self {
            sampler: VitalsSampler::new(),
            last: None,
        }
    }

    /// The current reading — cached, or sampled on a worker. The caller holds
    /// the lock throughout so concurrent askers queue behind one probe and
    /// then read its result from the cache.
    async fn get(&mut self) -> HostVitals {
        if let Some((at, vitals)) = self.last
            && at.elapsed() < VITALS_CACHE
        {
            return vitals;
        }
        let mut sampler = std::mem::take(&mut self.sampler);
        // A filesystem query can wait on storage. Keep both it and CPU priming
        // off Tokio's workers; the probe lock still coalesces concurrent asks.
        let Ok((sampler, vitals)) = tokio::task::spawn_blocking(move || {
            let vitals = sample_primed_vitals(
                || (sampler.sample(), sampler.has_reading()),
                || std::thread::sleep(VITALS_PRIME_GAP),
            );
            (sampler, vitals)
        })
        .await
        else {
            return HostVitals::default();
        };
        self.sampler = sampler;
        self.last = Some((Instant::now(), vitals));
        vitals
    }
}

/// Try one additional sample when CPU has a baseline but no percentage yet.
/// `has_reading` does not promise advancing counters: macOS can cache them.
/// Keep the second answer's other fields even if CPU remains unavailable.
fn sample_primed_vitals(
    mut sample: impl FnMut() -> (HostVitals, bool),
    wait: impl FnOnce(),
) -> HostVitals {
    let (vitals, has_reading) = sample();
    if vitals.cpu_percent.is_none() && has_reading {
        wait();
        sample().0
    } else {
        vitals
    }
}

// =============================================================================
// Sockets, and healing a wedged one
// =============================================================================

/// The daemon's [`LocalBackend`], wired with the pool's attached-bit probe when
/// this build hosts a pool. Without the pool the bit stays `None` ("unknown"),
/// which the dashboard reads as "don't offer a steal".
fn build_server_core() -> LocalBackend {
    let backend = LocalBackend::new();
    #[cfg(feature = "pty-pool")]
    let backend = backend.with_attached_probe(crate::pty_pool::attached_by_session);
    backend
}

/// Bind the control socket: parent dir 0700, socket 0600, so another user on
/// the host can't connect (mirrors the launcher socket). Any stale socket file
/// is cleared first — a SIGKILLed daemon never unlinks its own.
fn bind_control_socket(sock_path: &Path) -> Result<UnixListener> {
    if let Some(parent) = sock_path.parent() {
        state::create_dir_all_private(parent).context("create daemon socket directory")?;
    }
    let _ = std::fs::remove_file(sock_path);
    let listener =
        UnixListener::bind(sock_path).with_context(|| format!("bind {}", sock_path.display()))?;
    let _ = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600));
    Ok(listener)
}

/// Restore an accidentally removed control socket without disturbing the pool.
/// The daemon directory no longer lives under the login session's runtime
/// directory. If a rebind fails, `ensure` reports the failure without killing us.
fn rebind_if_socket_vanished(sock_path: &Path) -> Option<UnixListener> {
    if sock_path.exists() {
        return None;
    }
    match bind_control_socket(sock_path) {
        Ok(l) => {
            tracing::warn!(
                "control socket {} had vanished; rebound it without restarting the daemon",
                sock_path.display()
            );
            Some(l)
        }
        Err(e) => {
            tracing::debug!(
                "control socket {} is gone and cannot be rebound yet: {e}",
                sock_path.display()
            );
            None
        }
    }
}

/// RAII connection counter: increments on construction, decrements on drop — so
/// the count is correct even if `handle_conn` panics (a bare `fetch_sub` after
/// the call would leak on unwind, pinning the idle watchdog's `conns > 0`).
struct ConnGuard(Arc<AtomicUsize>);

impl ConnGuard {
    fn new(conns: Arc<AtomicUsize>) -> Self {
        conns.fetch_add(1, Ordering::SeqCst);
        Self(conns)
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

// =============================================================================
// Change notification
// =============================================================================

/// Serve one dashboard connection: handshake, then multiplex the subscription
/// push with request/response until the peer hangs up.
async fn handle_conn(
    stream: tokio::net::UnixStream,
    backend: Arc<LocalBackend>,
    vitals: Arc<tokio::sync::Mutex<VitalsProbe>>,
    mut changes: broadcast::Receiver<()>,
    host: String,
) -> std::io::Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);

    // Expect Hello first; reply Welcome. An unusable version still gets a
    // Welcome (so the client can read our version and report), then we close.
    let Some(ClientFrame::Hello { protocol, .. }) = read_frame(&mut rd).await? else {
        return Ok(());
    };
    write_frame(
        &mut wr,
        &ServerFrame::Welcome {
            server_version: VERSION.to_string(),
            protocol: PROTOCOL_VERSION,
            host,
        },
    )
    .await?;
    // Only a client *below* the floor is refused — a newer one is fine, since
    // both sides now decode unknown frames/fields tolerantly (protocol §3).
    if !protocol_compatible(protocol) {
        tracing::warn!("refusing client protocol {protocol} (floor is {PROTOCOL_MIN})");
        return Ok(());
    }

    let mut subscribed = false;
    let mut last_sent: HashMap<SessionKey, LauncherState> = HashMap::new();

    // read_frame uses read_exact: cancelling it at a notification/completion
    // can discard a partial length or payload. One reader owns that progress.
    let (frames_tx, mut frames) = tokio::sync::mpsc::channel(32);
    let reader = tokio::spawn(async move {
        loop {
            let frame = read_frame::<_, ClientFrame>(&mut rd).await;
            let ended = !matches!(&frame, Ok(Some(_)));
            if frames_tx.send(frame).await.is_err() || ended {
                break;
            }
        }
    });
    let (replies_tx, mut replies_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = async {
    loop {
        tokio::select! {
            Some(reply) = replies_rx.recv() => {
                write_frame(&mut wr, &reply).await?;
            }
            frame = frames.recv() => {
                let Some(Some(frame)) = frame.transpose()? else { return Ok(()) };
                match frame {
                    ClientFrame::Hello { .. } => {} // already handshaken; ignore
                    ClientFrame::Subscribe => {
                        let sessions = backend.list_sessions();
                        last_sent = sessions.iter().map(|s| (s.key(), s.clone())).collect();
                        write_frame(&mut wr, &ServerFrame::Snapshot { sessions }).await?;
                        subscribed = true;
                    }
                    ClientFrame::ListResumable { req_id, limit, cached_only, per_agent, tower_codex } => {
                        let backend = backend.clone();
                        let tx = replies_tx.clone();
                        // Inventory can wait on an agent's daemon or history
                        // store. Keep host control and pushed updates flowing.
                        tokio::spawn(async move {
                            let (candidates, errors) = tokio::task::spawn_blocking(move || {
                                if tower_codex {
                                    backend.canonical_resume(crate::tower_resume::snapshot(limit, cached_only, per_agent))
                                } else {
                                    backend.list_resumable_snapshot(limit, cached_only, per_agent)
                                }
                            })
                                .await.unwrap_or_else(|error| (Vec::new(), vec![format!("Resume inventory worker failed: {error}")]));
                            let _ = tx.send(ServerFrame::Resumable { req_id, candidates, errors, cached: cached_only, tower_codex });
                        });
                    }
                    ClientFrame::KillSession { req_id, key, cleanup } => {
                        // The key is re-resolved to a live pid inside the
                        // backend, so a stale mirror can't make us signal a
                        // recycled pid.
                        let tx = replies_tx.clone();
                        // The operation remains owned by this host even if its
                        // requesting dashboard disconnects before the reply.
                        tokio::spawn(async move {
                            let reply = kill_session_reply(req_id, key, cleanup).await;
                            let _ = tx.send(reply);
                        });
                    }
                    ClientFrame::OpenSession { req_id, spec } => {
                        let reply = tokio::task::block_in_place(|| open_session_reply(req_id, spec));
                        write_frame(&mut wr, &reply).await?;
                    }
                    ClientFrame::SetSessionFlags { req_id, key, flags } => {
                        let ok = backend.set_session_flags(&key, flags);
                        write_frame(&mut wr, &ServerFrame::FlagsSet { req_id, ok }).await?;
                    }
                    ClientFrame::ListRecentDirs { req_id } => {
                        let cwds = backend.recent_dirs();
                        write_frame(&mut wr, &ServerFrame::RecentDirs { req_id, cwds }).await?;
                    }
                    ClientFrame::ForgetRecentDir { req_id, cwd } => {
                        let ok = backend.forget_recent_cwd(&cwd);
                        write_frame(&mut wr, &ServerFrame::RecentDirForgotten { req_id, ok })
                            .await?;
                    }
                    ClientFrame::CompletePath { req_id, prefix } => {
                        let matches = backend.complete_path(&prefix);
                        write_frame(&mut wr, &ServerFrame::PathCompletions { req_id, matches }).await?;
                    }
                    ClientFrame::CheckDir { req_id, path } => {
                        let exists = backend.dir_exists(&path);
                        write_frame(&mut wr, &ServerFrame::DirChecked { req_id, exists }).await?;
                    }
                    ClientFrame::GetVitals { req_id } => {
                        // Cached across every connection, so a host watched by
                        // three dashboards is still probed once per window.
                        let probe = vitals.clone();
                        let tx = replies_tx.clone();
                        tokio::spawn(async move {
                            let vitals = probe.lock().await.get().await;
                            let _ = tx.send(ServerFrame::Vitals { req_id, vitals });
                        });
                    }
                    ClientFrame::GetCodexConfig { req_id } => {
                        let result = cm_core::config::read_codex();
                        write_frame(&mut wr, &codex_config_reply(req_id, result)).await?;
                    }
                    ClientFrame::SetCodexConfig { req_id, config } => {
                        let result = cm_core::config::write_codex(&config)
                            .and_then(|()| cm_core::config::read_codex());
                        write_frame(&mut wr, &codex_config_reply(req_id, result)).await?;
                    }
                    ClientFrame::GetVcsStatus { req_id, cwd, refresh_remote, ssh_auth_sock } => {
                        let deadline = std::time::Instant::now() + cm_core::vcs::STATUS_LIMIT;
                        let tx = replies_tx.clone();
                        tokio::spawn(async move {
                            let snapshot = tokio::task::spawn_blocking(move || cm_core::vcs::dashboard_status(&cwd, refresh_remote, ssh_auth_sock.as_deref(), deadline))
                                .await
                                .unwrap_or_else(|_| cm_core::vcs::VcsSnapshot {
                                    outcome: cm_core::vcs::VcsOutcome::Error,
                                    ..Default::default()
                                });
                            let _ = tx.send(ServerFrame::VcsStatus { req_id, snapshot });
                        });
                    }
                    ClientFrame::VcsPush { req_id, .. } | ClientFrame::VcsPull { req_id, .. } => {
                        write_frame(&mut wr, &ServerFrame::VcsCommandDone {
                            req_id, ok: false, message: "update the dashboard to use checked Git commands".into(),
                        }).await?;
                    }
                    ClientFrame::PrepareVcs { req_id, cwd, push, ssh_auth_sock } => {
                        let deadline = std::time::Instant::now() + cm_core::vcs::COMMAND_LIMIT;
                        let tx = replies_tx.clone();
                        tokio::spawn(async move {
                            let result = tokio::task::spawn_blocking(move || if push {
                                cm_core::vcs::prepare_push(&cwd, deadline).map(cm_core::protocol::VcsPlan::from)
                            } else {
                                cm_core::vcs::prepare_pull_with_agent(&cwd, ssh_auth_sock.as_deref(), deadline).map(cm_core::protocol::VcsPlan::from)
                            })
                                .await.unwrap_or_else(|_| Err("git failed".into()));
                            let (plan, error) = match result {
                                Ok(plan) => (Some(Box::new(plan)), None),
                                Err(error) => (None, Some(error)),
                            };
                            let _ = tx.send(ServerFrame::VcsPrepared { req_id, plan, error });
                        });
                    }
                    ClientFrame::RunVcs { req_id, cwd, plan, ssh_auth_sock } => {
                        spawn_vcs_command(replies_tx.clone(), req_id, cwd, plan, ssh_auth_sock);
                    }
                    // A newer client's frame we don't know. Ignoring it keeps
                    // the connection alive (protocol §3 forward tolerance); a
                    // request-shaped one simply never gets its reply, which the
                    // client already treats as unreachable.
                    ClientFrame::Unknown => {
                        tracing::debug!("ignoring an unknown client frame (newer peer?)");
                    }
                }
            }
            recv = changes.recv(), if subscribed => {
                match recv {
                    // A real change, or a lag (we dropped some signals): either
                    // way re-read and diff, which is self-correcting.
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        push_changes(&mut wr, &backend, &mut last_sent).await?;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
    }.await;
    reader.abort();
    result
}

async fn kill_session_reply(
    req_id: u64,
    key: SessionKey,
    cleanup: cm_core::backend::CleanupPolicy,
) -> ServerFrame {
    let result = tokio::task::spawn_blocking(move || LocalBackend::kill_session(&key, cleanup))
        .await
        .context("session cleanup worker failed")
        .and_then(|result| result);
    use cm_core::backend::SessionRemoval;
    let (ok, forced, error) = match result {
        Ok(SessionRemoval::Signalled) => (true, None, None),
        Ok(SessionRemoval::AlreadyGone) => (false, None, None),
        Ok(SessionRemoval::Forced(reason)) => (true, Some(reason), None),
        Err(error) => {
            let home = cm_core::paths::host_home();
            let message = format!("{error:#}");
            let message = if home.len() > 1 {
                message.replace(&home, "~")
            } else {
                message
            };
            (false, None, Some(message))
        }
    };
    ServerFrame::Killed {
        req_id,
        ok,
        forced,
        error,
    }
}

/// Re-read the live sessions and push a `Delta` for each new/changed one and a
/// `Removed` for each gone, against what this connection last saw.
async fn push_changes(
    wr: &mut tokio::net::unix::OwnedWriteHalf,
    backend: &LocalBackend,
    last_sent: &mut HashMap<SessionKey, LauncherState>,
) -> std::io::Result<()> {
    let cur: HashMap<SessionKey, LauncherState> = backend
        .list_sessions()
        .into_iter()
        .map(|s| (s.key(), s))
        .collect();
    for key in last_sent.keys() {
        if !cur.contains_key(key) {
            write_frame(wr, &ServerFrame::Removed { key: key.clone() }).await?;
        }
    }
    for (pid, state) in &cur {
        if last_sent.get(pid) != Some(state) {
            write_frame(
                wr,
                &ServerFrame::Delta {
                    state: Box::new(state.clone()),
                },
            )
            .await?;
        }
    }
    *last_sent = cur;
    Ok(())
}

/// Watch the `sessions/` dir; signal the broadcast on any non-Access change.
/// Also watches every backend's out-of-band store
/// ([`AgentKind::out_of_band_watch_paths`]) — today that is Codex's title
/// sqlite alone: a rename touches only that file, so without this wake a remote
/// rename wouldn't reach subscribers until some other session event fired. The
/// wake just triggers the normal re-read + diff; the actual sqlite read is
/// gated on store changes and a one-second floor inside `LocalBackend`'s title
/// overlay; launches, thread switches and status changes bypass both gates.
/// A deferred read schedules another broadcast at the deadline; an
/// unchanged diff pushes nothing. Best-effort: a missing store isn't watched.
fn start_sessions_watcher(tx: broadcast::Sender<()>) -> notify::Result<notify::RecommendedWatcher> {
    let paths = AgentKind::ALL
        .iter()
        .flat_map(|agent| agent.out_of_band_watch_paths());
    cm_core::backend::watch_session_changes(paths, move || {
        let _ = tx.send(());
    })
}

fn spawn_vcs_command(
    tx: tokio::sync::mpsc::UnboundedSender<ServerFrame>,
    req_id: u64,
    cwd: String,
    plan: Box<cm_core::protocol::VcsPlan>,
    ssh_auth_sock: Option<String>,
) {
    let deadline = std::time::Instant::now() + cm_core::vcs::COMMAND_LIMIT;
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            if plan.is_push() {
                let prepared = plan.into_push_command()?;
                cm_core::vcs::execute_push_with_agent(
                    &cwd,
                    &prepared,
                    ssh_auth_sock.as_deref(),
                    deadline,
                )
            } else {
                let prepared = plan.into_prepared_pull()?;
                cm_core::vcs::execute_pull_with_agent(
                    &cwd,
                    &prepared,
                    ssh_auth_sock.as_deref(),
                    deadline,
                )
            }
        })
        .await;
        let (ok, message) = match result {
            Ok(Ok(message)) => (true, message),
            Ok(Err(message)) => (false, message),
            Err(_) => (false, "git failed".to_string()),
        };
        let _ = tx.send(ServerFrame::VcsCommandDone {
            req_id,
            ok,
            message,
        });
    });
}

/// Best-effort diagnostic label; the dashboard owns the display label.
fn host_label() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "captain-miao-host".to_string())
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_vcs_commands_are_refused_and_connection_survives() {
        let (mut dashboard, stream) = tokio::net::UnixStream::pair().unwrap();
        let (_changes, rx) = broadcast::channel(16);
        let server = tokio::spawn(handle_conn(
            stream,
            Arc::new(LocalBackend::new()),
            Arc::new(tokio::sync::Mutex::new(VitalsProbe::new())),
            rx,
            "test-host".into(),
        ));
        write_frame(
            &mut dashboard,
            &ClientFrame::Hello {
                client_version: VERSION.into(),
                protocol: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut dashboard).await.unwrap(),
            Some(ServerFrame::Welcome { .. })
        ));
        for request in [
            ClientFrame::VcsPush {
                req_id: 1,
                cwd: "/tmp".into(),
            },
            ClientFrame::VcsPull {
                req_id: 1,
                cwd: "/tmp".into(),
            },
        ] {
            write_frame(&mut dashboard, &request).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut dashboard))
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(reply, Some(ServerFrame::VcsCommandDone { req_id: 1, ok: false, message }) if message.contains("update the dashboard"))
            );
        }
        write_frame(
            &mut dashboard,
            &ClientFrame::PrepareVcs {
                req_id: 2,
                cwd: "/no/such/vcs-checkout".into(),
                push: true,
                ssh_auth_sock: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), read_frame(&mut dashboard))
                .await
                .unwrap()
                .unwrap(),
            Some(ServerFrame::VcsPrepared {
                req_id: 2,
                plan: None,
                error: Some(_)
            })
        ));
        drop(dashboard);
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_vitals_does_not_delay_host_requests() {
        let probe = Arc::new(tokio::sync::Mutex::new(VitalsProbe::new()));
        // Model a sample already waiting on storage. The next request must
        // remain serviceable while GetVitals waits for this shared probe.
        let held = probe.lock().await;
        let (mut dashboard, stream) = tokio::net::UnixStream::pair().unwrap();
        let (_changes, rx) = broadcast::channel(16);
        let server = tokio::spawn(handle_conn(
            stream,
            Arc::new(LocalBackend::new()),
            probe.clone(),
            rx,
            "test-host".into(),
        ));
        write_frame(
            &mut dashboard,
            &ClientFrame::Hello {
                client_version: VERSION.into(),
                protocol: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut dashboard).await.unwrap(),
            Some(ServerFrame::Welcome { .. })
        ));
        write_frame(&mut dashboard, &ClientFrame::GetVitals { req_id: 1 })
            .await
            .unwrap();
        write_frame(
            &mut dashboard,
            &ClientFrame::CheckDir {
                req_id: 2,
                path: "/".into(),
            },
        )
        .await
        .unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut dashboard)).await;
        drop(held);
        assert!(
            matches!(
                answer,
                Ok(Ok(Some(ServerFrame::DirChecked {
                    req_id: 2,
                    exists: true
                })))
            ),
            "pending vitals delayed the following request: {answer:?}"
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), read_frame(&mut dashboard))
                .await
                .unwrap()
                .unwrap(),
            Some(ServerFrame::Vitals { req_id: 1, .. })
        ));
        drop(dashboard);
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_inventory_allows_updates_and_cleanup() {
        const TEST: &str = "server::tests::pending_inventory_allows_updates_and_cleanup";
        if std::env::var_os("CM_TEST_PENDING_INVENTORY").is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env("CM_TEST_PENDING_INVENTORY", "1")
                .env("XDG_CONFIG_HOME", root.path())
                .env("XDG_STATE_HOME", root.path())
                .env("XDG_RUNTIME_DIR", root.path())
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        state::ensure_sessions_dir().unwrap();
        let endpoint = state::runtime_dir().join("codex.sock");
        state::create_dir_all_private(endpoint.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&endpoint).unwrap();
        cm_core::config::write_codex(&cm_core::agents::codex::CodexConfig {
            mode: cm_core::agents::codex::CodexMode::AppServer,
            endpoint: format!("unix://{}", endpoint.display()),
        })
        .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let codex = tokio::spawn(async move {
            // Hold the handshake to keep inventory pending, without executing
            // any Codex work or depending on a particular agent installation.
            let (stream, _) = listener.accept().await.unwrap();
            started_tx.send(()).unwrap();
            release_rx.await.unwrap();
            drop(stream);
        });
        let mut row = LauncherState::for_test(AgentKind::Codex, state::SessionStatus::Idle);
        row.launcher_pid = std::process::id();
        row.write().unwrap();
        let (mut dashboard, stream) = tokio::net::UnixStream::pair().unwrap();
        let (changes, rx) = broadcast::channel(16);
        let server = tokio::spawn(handle_conn(
            stream,
            Arc::new(LocalBackend::new()),
            Arc::new(tokio::sync::Mutex::new(VitalsProbe::new())),
            rx,
            "test-host".into(),
        ));
        write_frame(
            &mut dashboard,
            &ClientFrame::Hello {
                client_version: VERSION.into(),
                protocol: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut dashboard).await.unwrap(),
            Some(ServerFrame::Welcome { .. })
        ));
        write_frame(&mut dashboard, &ClientFrame::Subscribe)
            .await
            .unwrap();
        assert!(matches!(
            read_frame(&mut dashboard).await.unwrap(),
            Some(ServerFrame::Snapshot { .. })
        ));
        write_frame(
            &mut dashboard,
            &ClientFrame::ListResumable {
                req_id: 1,
                limit: 1,
                cached_only: false,
                per_agent: false,
                tower_codex: false,
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .unwrap()
            .unwrap();
        row.name = Some("Changed during inventory".into());
        row.write().unwrap();
        changes.send(()).unwrap();
        write_frame(
            &mut dashboard,
            &ClientFrame::KillSession {
                req_id: 2,
                key: SessionKey::from_launcher_pid(0),
                cleanup: cm_core::backend::CleanupPolicy::Required,
            },
        )
        .await
        .unwrap();
        let responsive = tokio::time::timeout(Duration::from_secs(2), async {
            let (mut delta, mut killed) = (false, false);
            while !delta || !killed {
                match read_frame(&mut dashboard).await.unwrap().unwrap() {
                    ServerFrame::Delta { state } if state.key() == row.key() => delta = true,
                    ServerFrame::Killed {
                        req_id: 2,
                        ok: false,
                        error: None,
                        ..
                    } => killed = true,
                    _ => {}
                }
            }
        })
        .await;
        release_tx.send(()).unwrap();
        codex.await.unwrap();
        // Both success and failure must eventually answer the inventory caller.
        let inventory = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ServerFrame::Resumable {
                    req_id: 1, errors, ..
                } = read_frame(&mut dashboard).await.unwrap().unwrap()
                {
                    assert!(errors.iter().any(|error| error.starts_with("Codex:")));
                    break;
                }
            }
        })
        .await;
        drop(dashboard);
        let _ = server.await;
        assert!(
            responsive.is_ok(),
            "pending inventory stalled host updates and cleanup"
        );
        assert!(
            inventory.is_ok(),
            "inventory caller never received its failure"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_cleanup_allows_updates_requests_and_fragmented_frames() {
        use cm_core::agents::codex::CodexMode;
        use tokio::io::AsyncWriteExt;
        const TEST: &str =
            "server::tests::pending_cleanup_allows_updates_requests_and_fragmented_frames";
        if std::env::var_os("CM_TEST_PENDING_CLEANUP").is_none() {
            let root = tempfile::tempdir_in("/tmp").unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env("CM_TEST_PENDING_CLEANUP", "1")
                .env("XDG_RUNTIME_DIR", root.path().join("run"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .status()
                .unwrap();
            assert!(status.success(), "isolated cleanup test failed");
            return;
        }
        state::ensure_sessions_dir().unwrap();
        let mut row = LauncherState::for_test(AgentKind::Codex, state::SessionStatus::Idle);
        row.launcher_pid = std::process::id();
        row.codex_mode = CodexMode::AppServer;
        row.codex_control = true;
        row.session_id = Some("test-thread".into());
        row.write().unwrap();
        let mut other_process = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut other = row.clone();
        other.launcher_pid = other_process.id().unwrap();
        other.codex_control = false;
        other.write().unwrap();
        let control_dir = state::runtime_dir().join("launchers");
        state::create_dir_all_private(&control_dir).unwrap();
        let control_path = control_dir.join(format!("{}.sock", row.launcher_pid));
        let control = UnixListener::bind(&control_path).unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let cleanup = tokio::spawn(async move {
            let (mut stream, _) = control.accept().await.unwrap();
            let request: String = read_frame(&mut stream).await.unwrap().unwrap();
            assert_eq!(request, "Stop");
            started_tx.send(()).unwrap();
            release_rx.await.unwrap();
            #[derive(serde::Serialize)]
            struct Reply {
                error: Option<String>,
            }
            write_frame(&mut stream, &Reply { error: None })
                .await
                .unwrap();
        });
        let (mut dashboard, stream) = tokio::net::UnixStream::pair().unwrap();
        let (changes, rx) = broadcast::channel(16);
        let server = tokio::spawn(handle_conn(
            stream,
            Arc::new(LocalBackend::new()),
            Arc::new(tokio::sync::Mutex::new(VitalsProbe::new())),
            rx,
            "test-host".into(),
        ));
        write_frame(
            &mut dashboard,
            &ClientFrame::Hello {
                client_version: VERSION.into(),
                protocol: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut dashboard).await.unwrap(),
            Some(ServerFrame::Welcome { .. })
        ));
        write_frame(&mut dashboard, &ClientFrame::Subscribe)
            .await
            .unwrap();
        assert!(matches!(
            read_frame(&mut dashboard).await.unwrap(),
            Some(ServerFrame::Snapshot { .. })
        ));
        write_frame(
            &mut dashboard,
            &ClientFrame::KillSession {
                req_id: 1,
                key: row.key(),
                cleanup: cm_core::backend::CleanupPolicy::Required,
            },
        )
        .await
        .unwrap();
        started_rx.await.unwrap();
        other.name = Some("Changed while cleanup waits".into());
        other.write().unwrap();
        changes.send(()).unwrap();
        write_frame(
            &mut dashboard,
            &ClientFrame::CheckDir {
                req_id: 2,
                path: "~".into(),
            },
        )
        .await
        .unwrap();
        let responsive = tokio::time::timeout(Duration::from_millis(250), async {
            let (mut changed, mut checked) = (false, false);
            while !changed || !checked {
                match read_frame(&mut dashboard).await.unwrap().unwrap() {
                    ServerFrame::Delta { state } if state.key() == other.key() => changed = true,
                    ServerFrame::DirChecked { req_id: 2, .. } => checked = true,
                    _ => {}
                }
            }
        })
        .await;
        // Split the next request across cleanup completion: the reader must
        // retain its prefix while the writer sends that unrelated reply.
        let mut packet = Vec::new();
        write_frame(
            &mut packet,
            &ClientFrame::CheckDir {
                req_id: 3,
                path: "~".into(),
            },
        )
        .await
        .unwrap();
        dashboard.write_all(&packet[..2]).await.unwrap();
        release_tx.send(()).unwrap();
        assert!(
            responsive.is_ok(),
            "one pending cleanup stalled unrelated updates and requests"
        );
        loop {
            if matches!(
                read_frame(&mut dashboard).await.unwrap(),
                Some(ServerFrame::Killed {
                    req_id: 1,
                    ok: true,
                    ..
                })
            ) {
                break;
            }
        }
        dashboard.write_all(&packet[2..]).await.unwrap();
        let reply = tokio::time::timeout(
            Duration::from_secs(2),
            read_frame::<_, ServerFrame>(&mut dashboard),
        )
        .await;
        assert!(
            matches!(
                reply,
                Ok(Ok(Some(ServerFrame::DirChecked { req_id: 3, .. })))
            ),
            "fragmented request was lost across cleanup completion"
        );
        drop(dashboard);
        server.await.unwrap().unwrap();
        cleanup.await.unwrap();
        other_process.kill().await.unwrap();
        for pid in [row.launcher_pid, other.launcher_pid] {
            std::fs::remove_file(state::sessions_dir().join(format!("{pid}.json"))).unwrap();
        }
        std::fs::remove_file(control_path).unwrap();
    }

    #[test]
    fn vitals_priming_preserves_both_advancing_and_unavailable_cpu() {
        let first = HostVitals {
            mem_used_bytes: Some(40),
            mem_total_bytes: Some(100),
            ..Default::default()
        };
        for cpu_percent in [Some(25.0), None] {
            let second = HostVitals {
                cpu_percent,
                mem_used_bytes: Some(50),
                disk_used_bytes: Some(60),
                disk_available_bytes: Some(40),
                ..first
            };
            let mut readings = [(first, true), (second, true)].into_iter();
            let mut waited = false;
            let result = sample_primed_vitals(
                || {
                    readings
                        .next()
                        .expect("priming must stop after two samples")
                },
                || waited = true,
            );
            assert!(waited, "a cold sampler gets one chance to prime CPU");
            assert!(readings.next().is_none());
            assert_eq!(result, second, "preserve absent CPU and the other readings");
        }
    }

    #[test]
    fn vitals_priming_skips_waits_for_ready_cpu_or_missing_counters() {
        for (cpu_percent, has_reading) in [(Some(25.0), true), (None, false)] {
            let first = HostVitals {
                cpu_percent,
                mem_used_bytes: Some(40),
                mem_total_bytes: Some(100),
                ..Default::default()
            };
            let mut readings = [(first, has_reading)].into_iter();
            let result = sample_primed_vitals(
                || readings.next().expect("no second sample is needed"),
                || panic!("no priming wait is needed"),
            );
            assert_eq!(result, first);
        }
    }

    /// Exercise the real OS sampler and shared cache, allowing partial readings.
    /// CPU availability depends on the OS: two successful reads can return the
    /// same counters. The deterministic tests above pin the priming policy.
    #[tokio::test]
    async fn vitals_probe_caches_available_readings_and_refreshes_after_expiry() {
        let mut probe = VitalsProbe::new();
        let first = probe.get().await;
        assert!(
            first
                .cpu_percent
                .is_none_or(|cpu| (0.0..=100.0).contains(&cpu))
        );

        let stamp = probe.last.expect("a probe was taken").0;
        let cached = probe.get().await;
        assert_eq!(cached, first);
        assert_eq!(
            probe.last.unwrap().0,
            stamp,
            "a second ask inside the window must not re-read the host"
        );

        // Once it expires, the next ask probes again.
        let Some(expired) = stamp.checked_sub(VITALS_CACHE * 2) else {
            return; // monotonic clock too young to fake an expiry
        };
        probe.last = Some((expired, first));
        let _ = probe.get().await;
        assert!(probe.last.unwrap().0 > expired);
    }

    /// What [`stop`] leans on: a condition already true costs no wait at all,
    /// and one that never becomes true gives up at the deadline instead of
    /// hanging. The first is why waiting for a daemon that exits promptly is
    /// invisible on an upgrade; the second is why a wedged host still reaches
    /// the escalation below it rather than pinning the ssh open.
    #[test]
    fn a_wait_returns_at_once_when_satisfied_and_gives_up_at_the_deadline() {
        let started = Instant::now();
        assert!(wait_until(Duration::from_secs(30), || true));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an already-true condition must not sleep"
        );

        let grace = Duration::from_millis(150);
        let started = Instant::now();
        assert!(!wait_until(grace, || false));
        assert!(started.elapsed() >= grace, "it must wait out the grace");
    }
}
