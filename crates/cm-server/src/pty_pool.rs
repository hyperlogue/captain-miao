//! Phase 3 pty pool — the `pty-daemon` and `attach` entrypoints that embed
//! libshpool. Only compiled with the `pty-pool` feature (the remote/Linux
//! build). The macOS dashboard client never runs these: it spawns
//! `ssh -t <host> miao-server attach <name>`, so `attach` (and the daemon the
//! server supervises) run on the *remote* after the ssh hop. See
//! `docs/remote-sessions.md` §8.
//!
//! Both dispatch through `libshpool::run`, which is `unsafe` because its daemon
//! path can double-fork to daemonize and is only sound while the process is
//! still single-threaded. So `main` routes these here *before* it builds the
//! tokio runtime (which spawns threads). captain-miao never sets libshpool's
//! autodaemonize env var — the server supervises the daemon as a foreground
//! child (§8), so no double-fork actually happens — but honoring the
//! pre-threads contract costs nothing and keeps the call sound.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use libshpool::Args;
use serde::Serialize;
use serde::de::DeserializeOwned;
use shpool_protocol::{ConnectHeader, ListReply, SessionStatus, VersionHeader};

/// captain-miao's private pool socket — resolved in cm-core so the server and
/// the `miao-client` list/attach tool agree on the path. A dedicated
/// path (not shpool's default) gives the pool its own session namespace, so
/// captain-miao sessions never collide with a user's own shpool/tmux — §8
/// isolation-by-construction.
pub(crate) fn pool_socket_path() -> PathBuf {
    crate::state::pool_socket_path()
}

/// The libshpool config captain-miao authors for its pool daemon. We pin
/// **simple** session-restore mode: on reattach libshpool just reconnects the
/// pty and issues SIGWINCH — it does **not** spool output and replay
/// scrollback. The agent TUIs (Claude/Codex) own the whole screen and redraw on
/// SIGWINCH, so a replayed screenful would only paint stale output over the
/// live redraw, and the spool costs memory per session for no benefit.
/// libshpool's default is `screen` (restore a screenful), so `simple` has to be
/// set explicitly. Pinned by `pool_config_is_simple_restore`.
/// `PoolHooks::session_spool` supplies mode restoration within that contract:
/// the existing output thread remembers protocols, never screen contents.
///
/// We also take libshpool's **detach keybinding away entirely**. Its daemon
/// scans every byte on the client→pty path for a chord, defaulting to
/// `Ctrl-Space Ctrl-q` (`daemon/shell.rs`) — a binding captain-miao never chose,
/// pointed at an escape hatch the dashboard already owns (`D`), sitting on a
/// prefix an agent TUI may want. An **empty list** is the disabling form, not
/// `action = "noop"`: the pump snips a matched sequence from the stream before
/// it dispatches, so `noop` would still swallow the keys, and a *partial* match
/// is held back until the next byte disambiguates it, so a lone `Ctrl-Space`
/// would still arrive late. With no bindings compiled, every byte misses on the
/// first transition and flows through untouched. Pinned by
/// `pool_config_has_no_keybindings`.
const POOL_CONFIG: &str = "session_restore_mode = \"simple\"\nkeybinding = []\n";

/// Path to the libshpool config captain-miao writes for its pool daemon. Lives
/// next to the pool socket in the per-user runtime dir; regenerated on every
/// daemon start, so it's safe to lose across reboots.
fn pool_config_path() -> PathBuf {
    crate::state::daemon_dir().join("pool-config.toml")
}

/// Write [`POOL_CONFIG`] to [`pool_config_path`] and return the path (to pass
/// via `--config-file`). Must run before starting the daemon: libshpool
/// *skips* a missing config file and silently falls back to its `screen`
/// default, so the file has to exist first.
fn write_pool_config() -> Result<PathBuf> {
    let path = pool_config_path();
    crate::state::write_private(&path, POOL_CONFIG)
        .with_context(|| format!("write pool config {}", path.display()))?;
    Ok(path)
}

/// The libshpool config captain-miao authors for the **attach client** in a
/// pooled session, from `--inherit-env`. It carries **only** `forward_env` —
/// the env-var *names* the attach should forward from its own environment into
/// the pool session the *first time* that session is created. The attach
/// client runs on the remote host in the container (it is what the dashboard's
/// `ssh miao-server attach` lands on), so it can read each value live from the
/// container env and ship it to the daemon — piercing libshpool's `env_clear`
/// scrub for the handful of names a container sets that the session needs.
///
/// Deliberately **not** the daemon-side [`POOL_CONFIG`]: that file governs
/// session-restore and keybinding, which are daemon concerns and must stay
/// there. `forward_env` alone belongs here because it is a property of the
/// attach path, not the daemon.
/// Every name is required to be [`cm_core::config::is_valid_env_name`]-shaped
/// before it gets here ([`run_attach`] filters, and the dashboard filters again
/// at config load), which is what lets this quote them by hand. Rust's `{:?}`
/// is *not* TOML escaping — it renders an unprintable as `\u{7f}`, which TOML
/// does not accept — and libshpool `return Err`s on a config it cannot parse
/// rather than skipping it, so a name that survived to here unvalidated would
/// take the whole attach down. `[A-Za-z_][A-Za-z0-9_]*` contains no character
/// TOML escapes, so a bare `"…"` is exact.
fn attach_config_body(names: &[String]) -> String {
    debug_assert!(
        names.iter().all(|n| cm_core::config::is_valid_env_name(n)),
        "attach_config_body needs pre-validated env names"
    );
    format!(
        "forward_env = [{}]\n",
        names
            .iter()
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Path to the per-session libshpool attach config. Namespaced by session
/// (`attach-config-<name>.toml`) so two concurrent attaches to different
/// sessions never race on one file, and regenerated on every attach.
fn attach_config_path(name: &str) -> PathBuf {
    crate::state::daemon_dir().join(format!("attach-config-{name}.toml"))
}

/// Write [`attach_config_body`] to [`attach_config_path`] and return the path
/// (to pass via `--config-file`). Mirror of [`write_pool_config`]: the file has
/// to exist before libshpool runs, else it silently falls back to default and
/// no env is forwarded.
///
/// `0600` via [`cm_core::state::write_private`], like the rest of the state
/// tree. This file lists the environment variables a session forwards,
/// which on a shared host tells every other local user which secrets are in
/// play.
fn write_attach_config(name: &str, names: &[String]) -> Result<String> {
    let path = attach_config_path(name);
    crate::state::write_private(&path, &attach_config_body(names))
        .with_context(|| format!("write attach config {}", path.display()))?;
    Ok(path.display().to_string())
}

/// True if a pty-daemon is already listening on `socket`. A bare connect is
/// enough: it's captain-miao's private socket in its per-user runtime dir, so
/// anything that accepts a connection there is our daemon. This is the liveness
/// half of zellij's socket-as-identity model; zellij additionally handshakes
/// because it scans a *shared* session-socket namespace, whereas we own exactly
/// one private socket.
fn socket_is_live(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

/// Liveness of the pool socket. Used by `server_pool::ensure_daemon` to wait for
/// a freshly-spawned daemon to bind.
pub(crate) fn daemon_is_live() -> bool {
    socket_is_live(&pool_socket_path())
}

enum DaemonStart {
    /// A live daemon already owns the socket — the entrypoint is a no-op.
    AlreadyRunning,
    /// No live daemon; safe to bind (any stale socket file has been cleared).
    Proceed,
}

/// Decide whether `run_daemon` should start, guarding the singleton the way
/// zellij guards its per-session server — the socket *is* the identity:
///
/// - a live daemon answers → don't race a second listener onto the same socket;
/// - the socket file lingers but nothing listens → it's **stale** (a daemon that
///   was SIGKILLed never unlinked it), so remove it, else libshpool's bind would
///   fail `EADDRINUSE`;
/// - no socket file → a normal cold start.
fn prepare_daemon_socket(socket: &Path) -> Result<DaemonStart> {
    if socket_is_live(socket) {
        return Ok(DaemonStart::AlreadyRunning);
    }
    if socket.exists() {
        std::fs::remove_file(socket)
            .with_context(|| format!("remove stale pool socket {}", socket.display()))?;
    }
    Ok(DaemonStart::Proceed)
}

/// Run a libshpool subcommand by parsing a synthetic argv with clap — the same
/// path the `shpool` binary uses. We can't construct `Commands::Attach` directly
/// (it's `#[non_exhaustive]`), and parsing also stays correct if libshpool adds
/// optional flags. The leading element is the (ignored) program name; `global`
/// are flags before the subcommand, `sub` is the subcommand + its flags. We pin
/// our private socket via `--socket`; libshpool namespaces its own runtime
/// scratch dir off the socket string, so the explicit path keeps both private to
/// us. Must be called before the tokio runtime is built.
fn run_shpool(global: &[&str], sub: &[&str]) -> Result<()> {
    run_shpool_with(global, sub, None)
}

/// [`run_shpool`] with libshpool's hook callbacks. Only the `daemon` subcommand
/// consults them (the attach path ignores the argument), and only the daemon
/// runs in the server's process, so this is where [`PoolHooks`] goes in.
fn run_shpool_with(
    global: &[&str],
    sub: &[&str],
    hooks: Option<Box<dyn libshpool::Hooks + Send + Sync>>,
) -> Result<()> {
    // libshpool binds the socket but doesn't create our custom socket's parent.
    let socket = pool_socket_path();
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let socket = socket.to_string_lossy().into_owned();
    let mut argv: Vec<String> = vec!["captain-miao-pty".into(), "--socket".into(), socket];
    argv.extend(global.iter().chain(sub).map(|s| s.to_string()));
    let args = Args::try_parse_from(&argv).context("building libshpool args")?;
    // Safety: callers run before the tokio runtime (hence any thread) is built;
    // see the module docs.
    unsafe { libshpool::run(args, hooks) }
}

/// Run the libshpool daemon in the foreground. Blocks until it exits.
///
/// Deduplicated at the entrypoint itself (not only via
/// `server_pool::ensure_daemon`): **at most one pty-daemon per user**. The pool
/// socket lives in the private [`crate::state::daemon_dir`] (0700), so a
/// single live socket there *is* the per-user singleton. If one already answers
/// we no-op; libshpool's own bind is the final backstop against a cold-start
/// race.
pub(crate) fn run_daemon() -> Result<()> {
    let socket = pool_socket_path();
    match prepare_daemon_socket(&socket)? {
        DaemonStart::AlreadyRunning => {
            eprintln!(
                "captain-miao: a pty-daemon is already running on {}",
                socket.display()
            );
            Ok(())
        }
        // `--no-daemonize` is load-bearing now: the merged daemon runs this on a
        // *thread* alongside the tokio runtime, so libshpool must never take its
        // own daemonize double-fork (a fork in a multithreaded process is unsafe).
        // captain-miao does its own detaching (`server::daemonize`, pre-threads).
        // `--config-file` pins simple session-restore (no scrollback replay) —
        // see `POOL_CONFIG`.
        DaemonStart::Proceed => {
            let config = write_pool_config()?;
            let config = config.to_string_lossy().into_owned();
            run_shpool_with(
                &["--no-daemonize", "--config-file", &config],
                &["daemon"],
                Some(Box::new(PoolHooks)),
            )
        }
    }
}

/// Serialize `value` the way libshpool's daemon expects (msgpack, struct-map).
/// Mirrors miao-client's `pool.rs`; the codec is pinned there by
/// `list_codec_roundtrips` and here by `busy_check_codec_roundtrips`, so a
/// libshpool protocol bump surfaces in both crates' tests.
fn shpool_encode<T: Serialize, W: Write>(value: &T, w: W) -> Result<()> {
    let mut ser = rmp_serde::Serializer::new(w).with_struct_map();
    value.serialize(&mut ser).context("encoding shpool frame")?;
    Ok(())
}

/// Read one msgpack value from `r` — rmp reads exactly one value's bytes, so
/// sequential calls on the same stream stay framed.
fn shpool_decode<T: DeserializeOwned, R: Read>(r: R) -> Result<T> {
    rmp_serde::from_read(r).context("decoding shpool frame")
}

/// The pool daemon's read-only list, including the current attachment's PID.
///
/// This is the *attach client's* reading, taken from a separate short-lived
/// process, and it is only used for the busy pre-check below — where a sample
/// is all there is. The daemon serves its own rows from [`ATTACHED`] instead.
fn pool_list_sessions() -> Result<Vec<shpool_protocol::Session>> {
    let stream =
        UnixStream::connect(pool_socket_path()).context("connecting to the pty pool socket")?;
    let _version: VersionHeader =
        shpool_decode(&stream).context("reading pool daemon version header")?;
    shpool_encode(&ConnectHeader::List, &stream).context("sending pool list request")?;
    let reply: ListReply = shpool_decode(&stream).context("reading pool session list")?;
    Ok(reply.sessions)
}

/// `pool session name → a client is attached`, maintained from the pool
/// daemon's own hooks rather than sampled with a `List`.
///
/// The distinction is the whole point. libshpool has no attached *flag*: its
/// `List` reconstructs the bit by `try_lock`ing the session's `SessionInner`,
/// which the attach path holds for exactly as long as a client is attached. So
/// any query is a sample, and a sample is stale the moment it is read — a
/// detach and a re-attach either side of the round trip both answer truthfully
/// and disagree. The hooks instead fire *in the daemon's own causal order*, so
/// what lands here is a sequence of transitions, not a series of guesses.
///
/// Ordering is safe even for a steal, which is the case that looks racy: the
/// stealing client cannot take `inner` until the kicked one releases it, and the
/// kicked one's `on_client_disconnect` fires *before* that release, so the
/// sequence is always `false` (old client) then `true` (new one).
///
/// It needs no seeding: the pool is a thread of *this* process
/// (`server::start_pool_thread`), so a daemon only now starting hosts no
/// sessions and the hooks have seen every one that can exist. Where the pool
/// thread found a socket already bound and stood down, the map simply stays
/// empty — every row's bit reads `None` ("unknown"), which the UI treats as
/// "don't offer a steal". The one leak is a session whose shell fails to spawn
/// after `on_new_session`: inert (no launcher, so no row ever names it) and
/// bounded by the daemon's own lifetime.
static ATTACHED: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);

/// The attached-bit overlay the daemon's server-core stamps onto the rows it
/// serves (`docs/remote-sessions.md` §10.2), so a dashboard can show
/// attached/detached per row and offer a steal only when one actually applies.
pub(crate) fn attached_by_session() -> HashMap<String, bool> {
    ATTACHED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// libshpool's callbacks into captain-miao, and the only writer of [`ATTACHED`].
///
/// Each one also wakes every subscriber, because an attach or a detach touches
/// nothing under `sessions/` — without this the notify watch never fires and a
/// dashboard's `attached` bit stays at whatever it was when some *unrelated*
/// session last wrote state. The rows most affected are the idle ones, which is
/// exactly what the steal confirm and the reconnect sweep act on.
///
/// Hooks run inline on the daemon's control path and must not block. Both
/// operations here are non-blocking: an uncontended `Mutex` and a `broadcast`
/// send that discards its own "no receivers" error.
struct PoolHooks;

impl PoolHooks {
    fn set(name: &str, attached: bool) {
        ATTACHED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), attached);
        crate::server::wake_subscribers();
    }
}

impl libshpool::Hooks for PoolHooks {
    fn session_input(&self, name: &str) -> Option<Box<dyn libshpool::SessionInput + Send>> {
        Some(Box::new(ClipboardInput {
            name: name.to_string(),
            parser: Default::default(),
        }))
    }

    fn session_spool(&self, _name: &str) -> Option<Box<dyn libshpool::SessionSpool + Send>> {
        Some(Box::new(ModeSpool::default()))
    }

    fn on_new_session(&self, name: &str) -> anyhow::Result<()> {
        // A session is created by its first attach, so it is born attached.
        Self::set(name, true);
        Ok(())
    }

    fn on_reattach(&self, name: &str) -> anyhow::Result<()> {
        Self::set(name, true);
        Ok(())
    }

    fn on_busy(&self, name: &str) -> anyhow::Result<()> {
        // Not a transition — a *corroboration*, and the one signal that arrives
        // when someone actively cares: a refused attach proves a client holds
        // the pty, so an entry that somehow says otherwise is wrong right now.
        Self::set(name, true);
        Ok(())
    }

    fn on_client_disconnect(&self, name: &str) -> anyhow::Result<()> {
        Self::set(name, false);
        Ok(())
    }

    fn on_shell_disconnect(&self, name: &str) -> anyhow::Result<()> {
        ATTACHED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        // The launcher's own state file usually goes first and the `sessions/`
        // watch catches it. This still earns the wake for a launcher killed
        // hard enough to skip its cleanup: the file is pruned on a re-read, and
        // nothing else would ever ask for one.
        crate::server::wake_subscribers();
        Ok(())
    }
}

/// Runs only on this attachment's input thread. Agent identity is resolved on
/// the paste key, since the first attach precedes the launcher's state file.
/// No metadata read or clipboard request belongs on ordinary typing.
struct ClipboardInput {
    name: String,
    parser: cm_core::clipboard::input::PasteInput,
}

impl libshpool::SessionInput for ClipboardInput {
    fn process(
        &mut self,
        bytes: &[u8],
        output: &mut dyn Write,
        stop: &std::sync::atomic::AtomicBool,
    ) -> std::io::Result<()> {
        let bytes = if bytes.is_empty() {
            self.parser.flush()
        } else {
            self.parser
                .process(bytes, || bridged_image_input(&self.name, stop))
        };
        if !stop.load(std::sync::atomic::Ordering::Relaxed) {
            output.write_all(&bytes)?;
        }
        Ok(())
    }

    fn pending(&self) -> bool {
        self.parser.pending()
    }
}

fn bridged_image_input(name: &str, stop: &std::sync::atomic::AtomicBool) -> Option<Vec<u8>> {
    if stop.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let states = crate::state::read_all_launcher_states();
    let session =
        crate::state::find_live_pool_session(&states, name, crate::state::is_process_alive)?;
    let encode = session.agent.clipboard_paste_encoder()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let path = runtime.block_on(async {
        tokio::select! {
            result = cm_core::clipboard::shim::paste_for_session(session.launcher_pid) => result.ok().flatten(),
            _ = tokio::time::sleep(Duration::from_secs(30)) => None,
            _ = async {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            } => None,
        }
    })?;
    Some(encode(&path))
}

/// Modes only: the pool's existing output thread owns all observation and
/// replay, including output emitted while no terminal is attached.
#[derive(Default)]
struct ModeSpool(cm_core::terminal_modes::TerminalModes);

impl libshpool::SessionSpool for ModeSpool {
    fn resize(&mut self, _: shpool_protocol::TtySize) {}

    fn process(&mut self, bytes: &[u8]) {
        self.0.process(bytes);
    }

    fn window_title(&self) -> Option<&[u8]> {
        None
    }

    fn restore_buffer(&self) -> Vec<u8> {
        self.0.restore_buffer()
    }
}

/// Whether the named pool session currently has a client attached.
/// `Ok(None)` = the pool has no such session.
fn pool_session_attached(name: &str, force: bool) -> Result<Option<bool>> {
    Ok(
        cm_core::state::list_pool_for_attach(name, force, pool_list_sessions)?
            .into_iter()
            .find(|s| s.name == name)
            .map(|s| matches!(s.status, SessionStatus::Attached)),
    )
}

/// Pre-flight for a plain interactive reattach — never for the
/// `--background --cmd` create path, where the daemon is deliberately minting
/// a fresh session. Refuses (with a distinct exit code, so the held window and
/// anything watching the process can tell the cases apart) the two situations
/// libshpool itself handles badly:
///
/// * **Stale name** ([`crate::state::ATTACH_EXIT_STALE`]): no live launcher
///   owns `name`. shpool never drops a dead-detached session from its table,
///   and an attach to it — or to a name it has never seen — silently *creates*
///   a bare login shell wearing the `cm-…` name. The check retries briefly:
///   right after a create, the attach window can beat the launcher's first
///   state-file write.
/// * **Busy** ([`crate::state::ATTACH_EXIT_BUSY`]): the session already has a
///   client. libshpool's own refusal prints to stderr but **exits 0**,
///   indistinguishable from a clean detach (the dashboard treats a closed
///   attach window as a detach), so it must be caught before libshpool runs.
///   Best-effort: a `List` failure falls through to libshpool, whose own
///   connect surfaces the error; a client attaching between this check and
///   ours hits libshpool's busy path as before.
///
/// `force` (the steal) skips only the **busy** half: libshpool's own attach
/// client implements the whole steal — on a busy session it sends a `Detach`,
/// kicking the other client (whose attach process simply exits, which that
/// dashboard already treats as a window-closed detach), then retries the dial.
/// The **stale-name** half is never skipped: resurrecting a dead name as a bare
/// login shell is not something a user can mean to force.
///
/// Returns the terminal modes the owning session's agent set in a window long
/// gone ([`cm_core::state::ReattachPrime`]), so the attach that passed the
/// guards can prime this terminal before libshpool takes over.
fn guard_plain_reattach(name: &str, force: bool) -> cm_core::state::ReattachPrime {
    let live = (0..10).find_map(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        let states = crate::state::read_all_launcher_states();
        crate::state::find_live_pool_session(&states, name, crate::state::is_process_alive)
            .map(|s| (s.launcher_pid, cm_core::state::ReattachPrime::of(s)))
    });
    let Some((launcher, prime)) = live else {
        eprintln!(
            "no live captain-miao session owns pool session {name:?} (it likely exited); \
             refusing to attach — attaching would resurrect the name as a bare shell. \
             Resume the session from the dashboard instead."
        );
        std::process::exit(crate::state::ATTACH_EXIT_STALE);
    };
    match pool_session_attached(name, force) {
        // `force` means the caller has already decided to kick the other
        // client, so libshpool's own steal is allowed to run.
        Ok(Some(true)) if force => {
            eprintln!("stealing pool session {name:?} from its attached client");
        }
        Ok(Some(true)) => {
            eprintln!(
                "pool session {name:?} already has a terminal attached (the pool is one \
                 client at a time); detach the other client first, or attach with --force \
                 to steal it"
            );
            std::process::exit(crate::state::ATTACH_EXIT_BUSY);
        }
        // A live launcher whose session the pool doesn't know: the pool was
        // restarted out from under it (or the name never existed). Attaching
        // would create a bare shell under the name — refuse.
        Ok(None) => {
            eprintln!(
                "the pty pool has no session named {name:?} (was the pool restarted?); \
                 refusing to attach"
            );
            std::process::exit(crate::state::ATTACH_EXIT_STALE);
        }
        Ok(Some(false)) | Err(_) => {}
    }
    // The agent may have exited while the previous attachment released its lock.
    if !crate::state::is_process_alive(launcher) {
        eprintln!("the launcher for pool session {name:?} exited during reattachment");
        std::process::exit(crate::state::ATTACH_EXIT_STALE);
    }
    prime
}

/// Attach to a pool session, proxying its pty to this terminal.
///
/// Three shapes, all landing on libshpool's one `attach` (which creates the
/// session when it doesn't exist and joins it when it does):
///
/// * **First attach to a reserved session** — the window the dashboard opens
///   right after `OpenSession`. There is a
///   [`crate::server_pool::PendingSession`] record waiting, so
///   this attach *is* the create: it runs the launcher as libshpool's `--cmd`
///   with this terminal already on the far end, which is the whole point of
///   reserving rather than creating (see `server_pool::open_in_pool`). The
///   stale-name guard is skipped — deliberately, since by construction no live
///   launcher owns the name yet.
/// * **Plain interactive reattach** — every later window for that session
///   (`Enter` on a detached row, auto-reattach, a steal), pre-flighted by
///   [`guard_plain_reattach`]. When the owning session's agent set terminal
///   modes (the alt screen, mouse tracking, a keyboard push), this path also
///   primes them into this terminal around the relay (see
///   [`cm_core::state::ReattachPrime`]) — the create path never does, because
///   there the agent's own startup sets up this very terminal.
/// * **Explicit `--cmd`/`--background`** — kept for a caller that wants to
///   create a session directly. Nothing in captain-miao takes this path
///   any more; the reservation flow replaced it.
///
/// Always `--no-daemonize`: captain-miao manages its own daemon (named
/// `pty-daemon`, not shpool's default `daemon`), so shpool's auto-launch — which
/// would re-exec `<exe> daemon` — must not fire.
pub(crate) fn run_attach(
    name: String,
    cmd: Option<String>,
    dir: Option<String>,
    background: bool,
    force: bool,
    log_file: Option<String>,
    inherit_env: Vec<String>,
) -> Result<()> {
    let (mut cmd, mut dir, mut log_file) = (cmd, dir, log_file);
    let mut prime = cm_core::state::ReattachPrime::default();
    if cmd.is_none() && !background {
        match crate::server_pool::claim_pending(&name) {
            Some(pending) => {
                tracing::info!(
                    target: "captain_miao::pool",
                    "creating reserved pool session {name:?} from this attach"
                );
                cmd = Some(pending.cmd);
                dir = Some(pending.dir);
                // Give the create somewhere to fail loudly (see `--log-file`
                // below). The eager server-side create used to pass this and
                // surface the tail as the dashboard's "Launch failed:" line;
                // now the create happens here, in a window whose stderr the user
                // can read — but only if libshpool is told to write anything at
                // all. Not removed on success: an attach that *is* the create
                // runs for the session's whole life, so there is no later moment
                // to clean up in, and the file is the first place to look when a
                // session comes up wrong.
                log_file.get_or_insert_with(|| {
                    let path = crate::state::state_dir()
                        .join("logs")
                        .join(format!("attach-{name}.log"));
                    // 0700 like the rest of the state tree: the log records the
                    // launcher command line and the session's cwd.
                    if let Some(parent) = path.parent() {
                        let _ = crate::state::create_dir_all_private(parent);
                    }
                    path.display().to_string()
                });
            }
            None => prime = guard_plain_reattach(&name, force),
        }
    }
    // `--log-file` is the only way to see the attach *client*'s logs: libshpool
    // writes non-daemon logs to `io::empty()` without it (its stderr writer is
    // daemon-only), and it `error!`s + exits 1 on failure — so a create that
    // fails leaves its reason nowhere unless this is set.
    let mut global: Vec<&str> = vec!["--no-daemonize"];
    if let Some(lf) = &log_file {
        global.push("--log-file");
        global.push(lf);
    }
    // When the dashboard asks for inherited env, author an attach config
    // carrying `forward_env` and hand libshpool the path. The file must exist
    // before `run_shpool` (it coalesces-style *skips* a missing config), and
    // the pushed `&str` must outlive the call — `attach_cfg` owns the String,
    // so the config path stays alive until `run_shpool` returns. The value of
    // each name is read live from *this* process's env (the container's) on the
    // host side, so it reaches a freshly-created session without sitting in
    // `POOL_CONFIG` or the dashboard.
    //
    // Filtered again on this side rather than trusted from the wire: this is a
    // positional CLI flag on `miao-server attach`, so the caller is whoever can
    // run the binary on this host, not necessarily a dashboard that already
    // validated. See `cm_core::config::is_valid_env_name`.
    let inherit_env: Vec<String> = inherit_env
        .into_iter()
        .filter(|n| {
            let ok = cm_core::config::is_valid_env_name(n);
            if !ok {
                tracing::warn!(
                    target: "captain_miao::pool",
                    "ignoring --inherit-env {n:?}: not an environment variable name"
                );
            }
            ok
        })
        .collect();
    let attach_cfg = if !inherit_env.is_empty() {
        Some(write_attach_config(&name, &inherit_env)?)
    } else {
        None
    };
    if let Some(cfg) = &attach_cfg {
        global.push("--config-file");
        global.push(cfg);
    }
    let mut sub: Vec<&str> = vec!["attach"];
    if background {
        sub.push("--background");
    }
    // libshpool's own steal: busy → send `Detach` → retry the dial (up to
    // 20×100ms). The session itself is undisturbed — a detach is clean, nothing
    // restarts — and the kicked client's attach process just exits.
    if force {
        sub.push("--force");
    }
    if let Some(c) = &cmd {
        sub.push("--cmd");
        sub.push(c);
    }
    if let Some(d) = &dir {
        sub.push("--dir");
        sub.push(d);
    }
    sub.push(&name);
    // Prime for older daemons; an updated pool replaces this snapshot with
    // the modes observed in its live byte stream. libshpool can process::exit
    // inside the relay, so cleanup must also run through atexit. Background
    // creates never take ownership of this process's terminal.
    let _terminal_guard = if background {
        None
    } else {
        Some(cm_core::terminal_modes::AttachTerminalGuard::new()?)
    };
    prime.enter();
    let result = run_shpool(&global, &sub);
    prime.leave();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use libshpool::Hooks;
    use std::os::unix::net::UnixListener;

    /// The attached bit as a state machine over the daemon's hooks, including
    /// the sequence a steal produces. The kicked client's `on_client_disconnect`
    /// always precedes the stealing client's `on_reattach` (it fires before the
    /// `inner` lock it is waiting on is released), so the pair must settle on
    /// *attached* — the inverse order would leave a held session looking free
    /// and put `Space A` on a row it cannot have.
    #[test]
    fn the_hooks_drive_the_attached_bit() {
        // A name of this test's own: `ATTACHED` is process-wide.
        let s = "cm-claude-hooks-1";
        let bit = || attached_by_session().get(s).copied();
        assert_eq!(bit(), None, "unknown until the session exists");

        PoolHooks.on_new_session(s).unwrap();
        assert_eq!(bit(), Some(true), "created by its first attach");

        PoolHooks.on_client_disconnect(s).unwrap();
        assert_eq!(bit(), Some(false));

        PoolHooks.on_reattach(s).unwrap();
        assert_eq!(bit(), Some(true));

        // The steal, in the order the daemon produces it.
        PoolHooks.on_client_disconnect(s).unwrap();
        PoolHooks.on_reattach(s).unwrap();
        assert_eq!(bit(), Some(true), "a steal ends attached, not free");

        PoolHooks.on_busy(s).unwrap();
        assert_eq!(bit(), Some(true), "a refusal proves someone holds it");

        PoolHooks.on_shell_disconnect(s).unwrap();
        assert_eq!(bit(), None, "the session is gone, not detached");
    }

    /// Pin this crate's copy of the shpool wire codec (struct-map msgpack,
    /// value-framed) — the busy pre-check's `List` must keep decoding what the
    /// daemon emits. Mirrors cm-client's `list_codec_roundtrips`.
    #[test]
    fn busy_check_codec_roundtrips() {
        let reply = ListReply {
            sessions: vec![shpool_protocol::Session {
                name: "cm-claude-1-1".into(),
                started_at_unix_ms: 0,
                last_connected_at_unix_ms: None,
                last_disconnected_at_unix_ms: None,
                status: SessionStatus::Attached,
                shell_pid: 123,
                attachments: Vec::new(),
                window_title: None,
            }],
        };
        let mut buf: Vec<u8> = Vec::new();
        shpool_encode(
            &VersionHeader {
                version: "0.0.0".into(),
            },
            &mut buf,
        )
        .unwrap();
        shpool_encode(&reply, &mut buf).unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        let _version: VersionHeader = shpool_decode(&mut cursor).unwrap();
        let got: ListReply = shpool_decode(&mut cursor).unwrap();
        assert_eq!(got.sessions[0].name, "cm-claude-1-1");
        assert!(matches!(got.sessions[0].status, SessionStatus::Attached));
    }

    fn temp_sock(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("cm-pty-{}-{}.sock", tag, std::process::id()))
    }

    #[test]
    fn proceeds_when_socket_absent() {
        let sock = temp_sock("absent");
        let _ = std::fs::remove_file(&sock);
        assert!(matches!(
            prepare_daemon_socket(&sock).unwrap(),
            DaemonStart::Proceed
        ));
    }

    #[test]
    fn reports_running_when_socket_live() {
        let sock = temp_sock("live");
        let _ = std::fs::remove_file(&sock);
        // A bound listener accepts connections (even without calling accept), so
        // the probe sees a live daemon.
        let _listener = UnixListener::bind(&sock).unwrap();
        assert!(matches!(
            prepare_daemon_socket(&sock).unwrap(),
            DaemonStart::AlreadyRunning
        ));
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn pool_config_is_simple_restore() {
        // The pool must not manage/restore scrollback. libshpool's default is
        // `screen`, so the authored config has to opt into `simple` explicitly.
        assert!(
            POOL_CONFIG
                .lines()
                .any(|l| l == r#"session_restore_mode = "simple""#),
            "authored config: {POOL_CONFIG:?}"
        );
    }

    #[test]
    fn pool_config_has_no_keybindings() {
        // An empty list, not a `noop` action: the input pump snips a matched
        // sequence before dispatching it, so `noop` still eats the keys.
        // Nothing else may appear under the key — a `[[keybinding]]` table
        // anywhere in this file would re-arm the scanner.
        assert!(
            POOL_CONFIG.lines().any(|l| l == "keybinding = []"),
            "authored config: {POOL_CONFIG:?}"
        );
        assert!(
            !POOL_CONFIG.contains("[[keybinding]]"),
            "authored config: {POOL_CONFIG:?}"
        );
    }

    #[test]
    fn attach_config_body_lists_forward_env() {
        // The attach config exists to carry `forward_env`; each requested name
        // becomes one quoted list element. It must not smuggle in the
        // daemon-side session-restore/keybinding knobs — those belong to
        // `POOL_CONFIG`, and a stray key here would override (or conflict with)
        // what the daemon was told.
        let body = attach_config_body(&["ANTHROPIC_API_KEY".into(), "OPENAI_API_KEY".into()]);
        assert_eq!(
            body,
            "forward_env = [\"ANTHROPIC_API_KEY\", \"OPENAI_API_KEY\"]\n"
        );
        assert!(!body.contains("session_restore_mode"));
        assert!(!body.contains("keybinding"));
    }

    #[test]
    fn attach_config_body_empty_is_empty_array() {
        // An empty forbid-list yields a valid (empty) TOML array, not a comment
        // or a bare line — libshpool must see a defined `forward_env`.
        assert_eq!(attach_config_body(&[]), "forward_env = []\n");
    }

    #[test]
    fn clears_stale_socket_and_proceeds() {
        let sock = temp_sock("stale");
        let _ = std::fs::remove_file(&sock);
        // Bind then drop: Rust's UnixListener leaves the socket file on disk but
        // nothing listens — exactly the leftover a SIGKILLed daemon leaves.
        let listener = UnixListener::bind(&sock).unwrap();
        drop(listener);
        assert!(sock.exists(), "dropped UnixListener should leave the file");
        assert!(matches!(
            prepare_daemon_socket(&sock).unwrap(),
            DaemonStart::Proceed
        ));
        assert!(!sock.exists(), "stale socket should have been removed");
    }
}
