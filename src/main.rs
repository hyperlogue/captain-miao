//! `miao` — the dashboard: the ratatui TUI that monitors and manages sessions, in
//! Kitty, locally and over ssh. It also carries the `claude`/`codex`/`hook`
//! entrypoints (so a local launch needs only this one binary) and `focus`. The
//! headless per-host daemon + pty pool is the separate `miao-server`
//! binary; shared logic lives in `cm-core`.
//!
//! The binary is `miao` while the package (and the project) stays `captain-miao` —
//! see the `[[bin]]` note in `Cargo.toml`.

mod app;
mod backend;
mod config;
mod server_payload;
mod sleep;
mod ssh_forward;
mod terminal;
mod tower;
mod tower_archive;

// Core modules re-exported at the crate root so the dashboard's `crate::state`,
// `crate::agent`, `crate::protocol`, `crate::init_tracing` paths resolve unchanged.
pub use cm_core::logging::init_tracing;
pub use cm_core::{agent, protocol, roots, state};

use anyhow::Result;
use clap::{Parser, Subcommand};

/// `--version`'s long form: the version, plus which `miao-server`
/// builds this binary can deploy to a remote host.
///
/// That inventory is decided at *build* time (by `CM_SERVER_PAYLOAD_MANIFEST`,
/// which `cargo xtask dist` writes), so no amount of looking at config or state
/// can answer it — `--version` is the
/// only place it can honestly live, and with several dashboard variants shipping
/// it is also how you tell two of them apart. `-V` keeps the bare version for
/// scripts.
fn long_version() -> &'static str {
    static LONG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LONG.get_or_init(|| {
        format!(
            "{}\n{}",
            env!("CARGO_PKG_VERSION"),
            server_payload::describe()
        )
    })
}

#[derive(Parser)]
#[command(
    name = "miao",
    version,
    long_version = long_version(),
    about = "Monitor and manage Claude Code sessions in Kitty or zellij"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch a coding agent with hooks injected for session tracking.
    ///
    /// The first positional after the backend name is the working directory
    /// (defaults to `.`) unless it begins with `-`, in which case it — and
    /// everything after it — is forwarded to the agent, so `miao launch claude
    /// --resume` works. See `cli::split_cwd`.
    Launch {
        /// Which backend to run: `claude`, `codex`, `reasonix`, `kimi`, `grok`,
        /// `opencode`, `pi`, `antigravity` or `omp`.
        ///
        /// A free-form string resolved by `AgentKind::from_cli` rather than a
        /// clap subcommand per backend: that keeps one authority over the names,
        /// and a new backend then costs nothing here at all.
        agent: String,
        /// Working directory (first positional, unless it starts with `-`)
        /// followed by any extra arguments passed straight to the agent.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Handle an agent hook event (called by hook scripts)
    Hook {
        /// Hook event type
        event: String,

        /// Launcher socket path. Falls back to $CAPTAIN_MIAO_SOCK when omitted
        /// (Codex hooks read it from the environment to keep its profile stable).
        #[arg(long)]
        sock: Option<String>,

        /// Which backend's hook payload to parse.
        #[arg(long, default_value = "claude")]
        agent: String,
    },

    /// Focus the dashboard window and (with --window-id) flag the session
    /// running in that Kitty window so its bell indicator lights up. Bind
    /// to a Kitty key with `launch --type=background miao focus
    /// --window-id @active-kitty-window-id` to ring the bell from any
    /// Claude Code session.
    Focus {
        /// Kitty window id whose session should have its bell flag set.
        /// When omitted, just focuses the dashboard.
        #[arg(long)]
        window_id: Option<terminal::WindowId>,
    },

    /// Report that an attach window's session ended, so the dashboard can drop
    /// its window binding at once instead of waiting for a periodic window-tree
    /// snapshot to notice. Invoked by the wrapper the dashboard puts around
    /// every attach command — not something to run by hand, hence hidden.
    #[command(hide = true)]
    AttachExited {
        /// The host the attached session lives on.
        #[arg(long)]
        host: String,

        /// The session's binding token (its pool session name).
        #[arg(long)]
        token: String,

        /// Unique identifier of this attach wrapper. Older wrappers omit it.
        #[arg(long)]
        attach_id: Option<String>,

        /// The attach command's exit status, which tells a session that ran and
        /// ended from one that was refused on arrival — the wrapper holds the
        /// latter's window open so its error stays readable.
        #[arg(long)]
        status: Option<i32>,

        /// Wall-clock seconds the attach ran, measured by the wrapper. The
        /// dashboard's own binding age is monotonic and so stops during a
        /// suspend; this doesn't.
        #[arg(long)]
        held_secs: Option<u64>,
    },

    /// The clipboard bridge: let an agent in a pooled session read this
    /// machine's clipboard. Spawned and supervised by the dashboard, not
    /// something to run by hand.
    Clipboard {
        #[command(subcommand)]
        action: ClipboardAction,
    },
}

impl Commands {
    /// The passthrough args of a launch, or `None` for every other subcommand —
    /// what the terminal gate keys on.
    ///
    /// Deliberately keyed on the *variant* and not on a resolved backend: an
    /// agent name this build can't parse is still a launch, and the gate must
    /// not mistake it for the dashboard on a headless pool host. Resolving the
    /// name is the dispatch's job, where a bad one can be reported.
    fn launch_args(&self) -> Option<&[String]> {
        match self {
            Commands::Launch { args, .. } => Some(args),
            _ => None,
        }
    }
}

/// Actions for the clipboard bridge. `serve` is the only one the dashboard's own
/// binary needs; the shim and `clipboard paste` live in `miao-server`, which is
/// what runs on the machine the *agent* is on.
#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
enum ClipboardAction {
    /// Serve this machine's clipboard on an owner-only unix socket, until the
    /// parent process goes away.
    ///
    /// Exits when its **stdin closes** — that is how it learns the dashboard
    /// died, even to a SIGKILL. Run by hand from a terminal it therefore lives
    /// until Ctrl-D; run with stdin on `/dev/null` it exits at once.
    Serve,
    #[command(hide = true)]
    TowerRead { grant: std::path::PathBuf },
    #[command(hide = true)]
    TowerAttach {
        tower_socket: std::path::PathBuf,
        grant: std::path::PathBuf,
        id: String,
        target: String,
        #[arg(last = true, allow_hyphen_values = true)]
        ssh_options: Vec<String>,
    },
}

fn main() -> Result<()> {
    // Tower's launcher and the hooks it injects call this executable with
    // Tower's own arguments, which are not `miao` commands.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(result) = tower::helper(&args) {
        return Ok(result?);
    }
    let cli = Cli::parse();

    // The clipboard server wants a **current-thread** runtime, so it is
    // dispatched here rather than in `async_main`. On macOS its pasteboard read
    // is a synchronous AppKit call that expects the process's main thread; with
    // one thread every task is polled there, which is the whole reason the server
    // is a separate process. A multi-thread runtime would silently throw that
    // away. (Its accept loop also never spawns — see `clipboard::serve`.)
    if let Some(Commands::Clipboard { action }) = &cli.command {
        cm_core::logging::init_stderr_tracing("clipboard");
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                match action {
                    ClipboardAction::Serve => cm_core::clipboard::serve::run().await,
                    ClipboardAction::TowerRead { grant } => {
                        backend::tower_clipboard::read(grant).await
                    }
                    ClipboardAction::TowerAttach {
                        tower_socket,
                        grant,
                        id,
                        target,
                        ssh_options,
                    } => {
                        backend::tower_clipboard::attach(
                            tower_socket,
                            grant,
                            id,
                            target,
                            ssh_options,
                        )
                        .await
                    }
                }
            });
    }

    // The dashboard is entirely async (the TUI, or a launcher/hook/focus). Build
    // the runtime and run it. (The pre-runtime daemon/pool dispatch that used to
    // live here moved to the `miao-server` binary.)
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(cli))
}

/// Commands that don't drive a terminal window and so must skip the
/// supported-terminal gate: the `hook` forwarder (runs wherever the agent runs,
/// including a headless remote pool) and a pooled launcher still carrying
/// `--pool-session`. Everything else drives a local Kitty/zellij window.
fn requires_terminal(command: &Option<Commands>) -> bool {
    // A pooled launcher carries `--pool-session` in its passthrough args here
    // (stripped later); it runs on a headless pool host, not in a terminal.
    if let Some(args) = command.as_ref().and_then(Commands::launch_args) {
        return !args.iter().any(|a| a == "--pool-session");
    }
    match command {
        // A hook is a thin forwarder (parse the agent's stdin JSON → send to the
        // launcher socket); it never touches a terminal and runs wherever the
        // agent runs.
        Some(Commands::Hook { .. }) => false,
        // A detach report is one file write, fired from a dying attach window's
        // trap. It drives no window, and gating it on the terminal would make it
        // fail exactly when the terminal is going away — the case it exists for.
        Some(Commands::AttachExited { .. }) => false,
        _ => true,
    }
}

async fn async_main(cli: Cli) -> Result<()> {
    // Most commands drive a terminal window and so require running inside a
    // supported terminal (Kitty or zellij); the `hook` forwarder and a pooled
    // launcher are exempt — see `requires_terminal`. Detection is delegated to
    // `terminal::supported_terminal_present` (the single detection owner,
    // honoring the `[terminal] backend` override) so the gate can't disagree
    // with the backend `terminal::get()` actually builds.
    if requires_terminal(&cli.command) && !terminal::supported_terminal_present() {
        eprintln!("captain-miao must be run inside a supported terminal (Kitty or zellij)");
        std::process::exit(1);
    }

    // Being *in* a supported terminal isn't the same as being able to drive it:
    // on Kitty every window op is a `kitten @` round-trip over a socket the user
    // has to enable, with a password that has to match across two config files.
    // So the backend detection settled on is asked to prove the channel works
    // (`terminal::verify_control`) before the dashboard commits to it. Fail
    // fast rather than start: without remote control the dashboard can't spawn,
    // focus, preview or move a window, and the password half doesn't even
    // *error* — kitty answers a password it doesn't accept by prompting in its
    // own window, so the first rc call would hang the loop forever with the TUI
    // already owning the screen. Here, stderr is still the user's terminal and
    // the diagnosis is readable.
    //
    // Dashboard-only: a launcher never touches the terminal (it self-reports its
    // window from the env), and `focus` is a single rc call whose own error
    // surfaces the same way — neither should be gated on a probe they'd pay for
    // and not need.
    if cli.command.is_none()
        && let Err(e) = terminal::verify_control().await
    {
        eprintln!("{e}");
        std::process::exit(1);
    }

    match cli.command {
        Some(Commands::Hook { event, sock, agent }) => {
            cm_core::cli::run_hook(&agent, &event, sock.as_deref()).await
        }
        Some(Commands::AttachExited {
            host,
            token,
            attach_id,
            status,
            held_secs,
        }) => {
            // A sentinel drop and nothing else — the dashboard's watcher on the
            // sessions dir turns it into a binding retirement. Deliberately not
            // a socket or a signal: this runs from a dying window's trap, so it
            // must not block, must not need the dashboard to be reachable, and
            // must survive the dashboard being restarted between the write and
            // the read.
            state::write_detach_report(&host, &token, attach_id, status, held_secs);
            Ok(())
        }
        Some(Commands::Focus { window_id }) => {
            // The terminal instance this focus process *drives* (the active
            // backend's identity, honoring the `[terminal] backend` override —
            // not the ambient env). The bell and the focus below are both
            // scoped to it: Kitty window ids and zellij pane ids overlap, so a
            // window/binding from another terminal names a different
            // namespace's window and must not be driven here.
            let my_identity = terminal::get().identity();
            // Drop the sentinel *before* focusing so the bell is already in
            // place by the time the dashboard's fs watcher reacts and the
            // user lands on it.
            if let Some(wid) = &window_id {
                state::write_bell_flag_for_window(wid, my_identity.as_deref());
            }
            // Verify the dashboard is actually alive before issuing a focus.
            // After an unclean exit the recorded window id is stale, so
            // `kitten focus-window` would fail with a kitten error and a
            // non-zero exit; surface a clean message instead and clear the
            // stale sentinels best-effort.
            let dashboard_pid = std::fs::read_to_string(state::dashboard_pid_path())
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            let alive = dashboard_pid.is_some_and(state::is_process_alive);
            match (alive, app::read_dashboard_window_id()) {
                (true, Some((dash_identity, dwid))) => {
                    // Only drive the dashboard's window when it was recorded in
                    // this same terminal instance; otherwise its id belongs to a
                    // foreign namespace and focusing it could grab an unrelated
                    // window. Skip cleanly (the bell, if any, was still dropped).
                    if dash_identity.is_some() && dash_identity != my_identity {
                        eprintln!(
                            "Dashboard runs in another terminal ({}); not focusing from here",
                            dash_identity.as_deref().unwrap_or("")
                        );
                        Ok(())
                    } else {
                        terminal::get().focus_window(&dwid).await
                    }
                }
                // Running, but it never recorded a window — its backend could
                // not name the one it sits in. The bell above is the whole of
                // what this command can do, and that is worth saying plainly:
                // reporting a live dashboard as absent would send the user
                // looking for one to start, and clearing the sentinels below
                // would throw away a pid that is still true.
                (true, None) => {
                    eprintln!("Dashboard is running but has no known window; not focusing");
                    Ok(())
                }
                _ => {
                    let _ = std::fs::remove_file(state::dashboard_window_id_path());
                    let _ = std::fs::remove_file(state::dashboard_pid_path());
                    eprintln!("No dashboard running");
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Clipboard { .. }) => {
            unreachable!("clipboard is dispatched in main() before the runtime")
        }
        // The one launcher subcommand. `from_cli` is the single authority on
        // backend names, so an unknown one is reported here — with the list —
        // rather than becoming a clap error about a subcommand that never
        // existed.
        Some(Commands::Launch { agent, args }) => {
            let backend = agent::AgentKind::from_cli(&agent).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown agent backend `{agent}`; this build launches: {}",
                    agent::AgentKind::ALL
                        .iter()
                        .map(|a| a.cli_subcommand())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            if tower::requested(&args) {
                tower::launch(backend, args).await
            } else {
                cm_core::cli::run_launch(backend, args).await
            }
        }
        None => app::run().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_terminal_dashboard_needs_terminal() {
        // The default (no subcommand) is the dashboard, which drives a terminal.
        assert!(requires_terminal(&None));
    }

    #[test]
    fn requires_terminal_hook_is_exempt() {
        // Hooks run wherever the agent runs — including a headless remote pool
        // with no terminal — so `miao hook` must not gate on one.
        assert!(!requires_terminal(&Some(Commands::Hook {
            event: "stop".into(),
            sock: None,
            agent: "claude".into(),
        })));
    }

    #[test]
    fn requires_terminal_plain_launcher_needs_terminal() {
        let cmd = Some(Commands::Launch {
            agent: "claude".into(),
            args: vec!["/work".into(), "--resume".into(), "sid".into()],
        });
        assert!(requires_terminal(&cmd));
    }

    #[test]
    fn clipboard_serve_parses() {
        // Nothing gates it on a terminal: `main` dispatches it ahead of the
        // runtime, so `requires_terminal` never sees it.
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.command);
        assert!(matches!(
            parse(&["miao", "clipboard", "serve"]).unwrap(),
            Some(Commands::Clipboard {
                action: ClipboardAction::Serve
            })
        ));
        // An unknown action is rejected rather than quietly accepted.
        assert!(parse(&["miao", "clipboard", "frobnicate"]).is_err());
        assert!(parse(&["miao", "clipboard"]).is_err());
    }

    /// Every backend must survive the round trip the dashboard actually makes:
    /// `open_session` builds an argv, a window runs it, and *this* binary's clap
    /// has to parse it back into the same backend. Built from `open_session`
    /// rather than from a literal, so the verb it emits and the verb clap
    /// accepts cannot drift apart — a launch that doesn't parse opens a window
    /// that dies on a clap error.
    #[test]
    fn every_backend_launches_under_the_name_it_advertises() {
        for &want in agent::AgentKind::ALL {
            let name = want.cli_subcommand();
            let plan = cm_core::backend::LocalBackend::default()
                .open_session(&cm_core::backend::OpenSpec {
                    agent: want,
                    cwd: "/work".to_string(),
                    resume: None,
                    worktree: None,
                })
                .expect("a known agent always plans");
            let cli = Cli::try_parse_from(plan.argv())
                .unwrap_or_else(|e| panic!("the argv for {name} must parse: {e}"));
            let cmd = cli.command.expect("a subcommand");
            let Commands::Launch { agent, args } = &cmd else {
                panic!("`miao launch {name}` must be a launch");
            };
            assert_eq!(
                agent::AgentKind::from_cli(agent),
                Some(want),
                "`miao launch {name}` resolved to the wrong backend"
            );
            assert_eq!(args, &["/work"]);
            // …and it drives a terminal, which is the gate most easily missed.
            assert!(requires_terminal(&Some(cmd)));
        }
    }

    /// A name this build can't drive still parses as a *launch*, so the terminal
    /// gate treats it as one and the dispatch gets to report it. Reversing that
    /// would send it down the dashboard path on a headless pool host.
    #[test]
    fn an_unknown_backend_name_is_still_a_launch() {
        let cli = Cli::try_parse_from(["miao", "launch", "nosuchagent", "/work"])
            .expect("clap validates the verb, not the backend name");
        let cmd = cli.command.expect("a subcommand");
        assert!(cmd.launch_args().is_some());
        assert!(agent::AgentKind::from_cli("nosuchagent").is_none());
    }

    #[test]
    fn requires_terminal_pooled_claude_is_exempt() {
        let cmd = Some(Commands::Launch {
            agent: "claude".into(),
            args: vec![
                "/work".into(),
                "--pool-session".into(),
                "cm-claude-7-1".into(),
            ],
        });
        assert!(!requires_terminal(&cmd));
    }
}
