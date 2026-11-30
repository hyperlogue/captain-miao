# Agent, state and host rules

Use for agent integration, hooks, session status, persistence, backend operations
and transports. For the host architecture and protocol rationale, consult
[remote sessions](../remote-sessions.md).

## Ownership and persistence

Session status flows from the agent hook through `miao hook` to the launcher's
Unix socket. The launcher writes session JSON; the dashboard re-reads it on
`notify` events rather than fetching status through IPC.

- State paths live in `crates/cm-core/src/state.rs` under
  `~/.local/state/captain-miao/`. Use `create_dir_all_private` (directories
  `0700`) and `write_json_atomic` (JSON `0600`): state contains prompts and cwds.
  State files regenerate or reset when deleted.
- Daemon control and pool sockets use `state::daemon_dir()` under the same
  state root as `server.pid`, independent of `XDG_RUNTIME_DIR`. `daemon ensure`
  preserves a live lock holder even when unreachable; only explicit stop can
  terminate it. Legacy socket aliases are owned by `daemon_compat`.
- Launcher and clipboard sockets use `$XDG_RUNTIME_DIR/captain-miao/`, falling
  back to `~/.local/state/captain-miao/run/`. macOS reaps `$TMPDIR`, so it cannot
  host long-lived sockets. ssh's `ssh_sock_dir` is the documented exception.
- All per-session flags are host-owned in `session-flags.json`, separate
  from the launcher's state file; preserve the launcher's single-writer rule.
  `cm-core::session_flags::SessionFlagsStore` owns automatic transitions,
  explicit writes and legacy migration for both direct-local and daemon use.
  Its file lock coordinates writers; the dashboard only adopts served flags.

## Agent integration

- `AgentKind` is serialized identity. Its single definition resolver selects
  behavior declared in each `agents/<name>/adapter.rs`; keep agent differences
  there rather than adding per-operation matches. Optional features return
  `None` or empty results. Capability declarations must agree with their argv,
  hook configuration or status observation; change those together.
- Configured `AgentAdapter`s own settings and return opaque `SessionTask`s.
  Load settings at the host operation, inject them when configuring the adapter,
  and capture them for each task. Hook and RPC execution stay private to the
  integration. Shared launcher code must not select an agent's execution mode.
- Tasks publish facts through `SessionPublisher`; only the launcher writes
  session JSON. Stop is cooperative: keep control alive after a retryable
  cleanup failure or persistence error. Long-lived Codex environment snapshots
  retain their lease-based lifetime beyond a launcher exit.
- Hook instances and transcript readers own mutable session state. Constructing
  a hook parser must not start observers. The running hook task activates them;
  do not recreate the hook instance per message or put private cursors in shared
  transcript facts.
- Inject Claude hooks per session via `--settings` and tear them down on exit.
  Keep them out of `~/.claude/settings.json`.
- Keep Claude's `--tmux` out of launch arguments. Its self-created tmux session
  matches the server identity but its binding never resolves.
- Mirror Claude's session file on the working/idle/background-shell axis,
  without edge tracking. Unreadable or unrecognized content maps to `None`
  (unchanged). Refinement is demote-only **except from `Idle`**, which the file
  can promote to `Active`. A queued prompt's `UserPromptSubmit` fires while it
  is queued, not when dequeued; only the file announces that turn via an about
  20ms idle blip followed by busy. Other promotions need outside corroboration:
  `promote_stale_background` requires the process tree to disprove background
  status, not just the file.
- captain-miao leaves worktree creation, naming, branches, base refs, enforcement
  and cleanup to the launched agent. `worktree_args` adds `--worktree [name]`
  only for a new session. Resume and restart omit it; the agent re-enters its
  own worktree.
- A synthetic home may return only entries the **agent** minted because the
  real home had no existing name to mirror (`SynthHome::adopted`). Refuse
  anything in `owned` or `copied`: those can contain our hooks and would enable
  them in unrelated sessions against a nonexistent socket. For agent state
  that is a directory, seed it in the real home (Kimi's `credentials/`) so temp
  files and renames both land there and cannot form a shadow.

## Tower backend

`TOWER_INTEGRATION` (formerly `CAPTAIN_MIAO_TOWER`, still accepted) selects
Tower locally. SSH hosts also require the per-host Tower toggle in `hosts.json`. `src/tower.rs`
owns the local side and the record-to-row mapping both sides use;
`src/backend/tower_remote.rs` owns the remote side.

- The older launcher, its hooks and `miao-server` stay in place and unchanged.
  Both launchers' sessions are always listed, stopped and flagged; the flag
  only selects the launcher for new sessions. Rows on the other one, and
  remote rows while Tower is selected, get `needs_restart`; the dashboard
  stamps it, like `host`.
- A window does not inherit the dashboard's environment. The launch argv
  carries `--tower`, so the flag need only be set where the dashboard starts.
- Tower calls this binary as `hook <harness> <event>` and `__agent env`.
  `main` answers those before clap parses anything; neither takes an option,
  which is what tells them from `miao hook <event> --agent …`.
- A Tower row keeps the launcher pid as its `SessionKey` and the dashboard's
  launch id as its Tower session id and binding token. Tower's records live
  below `tower/` in the state root; the launcher removes its own on exit.
- A pin is a Tower tag on those sessions, not a `session-flags.json` entry.
  Follow-up is Tower's `needs_attention`: the daemon raises it on its own
  transitions (a finished turn, a wait, an error, an unrequested exit) and
  miao only clears it (`session.attention.clear`), so turning it on by hand
  has no effect on a Tower session.
- Under pooled-localhost, this machine's `RemoteBackend` holds a local
  `TowerLink` (`RemoteBackend::connect_this_machine`) that reaches this
  machine's Tower socket directly and runs the same CLI through `/bin/sh` and
  the login shell, so it shares one daemon with dashboards reaching this
  machine over SSH. Embedded Tower sessions started
  in direct-local mode are not listed there. Other socket hosts get no link.
- On an SSH host, `RemoteBackend` holds a `TowerLink` beside its
  `miao-server` connection. It forwards the Tower daemon's socket over the
  shared ssh master (`forward_unix_socket`, as `miao-server`'s is, onto
  `state::tower_forward_sock`) and speaks Tower's protocol there through
  `tower-client`. One connection carries the `agents` subscription and session
  calls. A daemon predating `requests.concurrent.v1` pauses events during a call.
  Miao retries an unsent request once. If a sent request loses its reply,
  Miao can repeat an agent lookup, kill, tag patch or attention clear.
  It sends a session reservation only once because the first call may have succeeded.
  A plain resume that receives `already_managed` looks up the returned Tower ID
  with `agent.get`. A matching, attachable Tower terminal can reuse its window.
  A call timeout leaves the connection usable. Connection loss
  releases that generation's forward and socket path. The window runs `tower-cli attach`.
- The socket path comes from the daemon's `daemon status` report (`socket`),
  or, for a daemon that predates it and for hosts where Tower is disabled,
  from the probe: the login shell's `TOWER_SOCKET`, else
  `$XDG_STATE_HOME/tower/run/towerd.sock`, as `tower_pal::Paths::discover`
  places it.
- With the flag on, `TowerLink::ready` settles the host's Tower before
  events are followed and before each launch, which waits for it. One probe
  reports the platform, the `current` link under `~/.cache/captain-miao/tower/`,
  the first `tower-cli` whose `--version` runs (login `PATH`, then
  `current`), and whether this account runs a `tower` daemon. Without a
  working CLI, the embedded build (`server_payload::TOWER_PAYLOADS`, all three
  binaries) is uploaded. `daemon status` through that CLI decides: a daemon on
  this build's protocol major is used; with no daemon running, the embedded
  build is deployed if `current` is another, its daemon is started with
  `run --detach` from the login shell, and the link waits for it. Any other
  state is an error for the user to resolve, never a restart.
- miao talks to Tower only through the daemon's RPC and ignores the terminal
  pool: the daemon starts the `tower-terminal-pool` beside its own binary
  when a session first needs it, so a deployed daemon runs its own pool.
- Builds are never replaced in place: each lives in a directory named by its
  digest, and the deploy removes only builds no process runs from. A failed
  build is not re-sent for five minutes. Every CLI call passes `--no-start`
  and socket connections never start a daemon, so only `ready` starts Tower;
  a lost event stream makes it look again.
- Daemon-backed Codex opens explicitly request app-server, including resume
  and fork. `miao-server` serves the picker. Both peers set `tower_codex` on
  the inventory exchange, and the server queries the endpoint in the execution
  host's Tower configuration. Direct-local Tower reads Miao's Codex settings.
  The server also serves directory queries, vitals, Miao Codex config and VCS.
- A remote Tower row is keyed by a hash of its Tower id with the high bit
  set, clear of any real launcher pid; its `pool_session` is the Tower id,
  which is the binding token and decides the attach argv. Only owned, live
  records are listed. Kill confirmation for such a key waits on Tower alone.
- Trying the flag must not harm sessions on the other backend: marking is
  display only, every restart is the user's, and neither launcher removes the
  other's hooks (Grok's live in separate files; each hook routes only through
  its own launcher's environment). With the flag unset the link still
  follows each host's Tower, with no deploy or start, so its sessions stay
  operable; new sessions go to `miao-server`.
- Socket calls carry an empty caller context, so Tower treats the dashboard
  as a person even when it runs inside an agent session. The attach window's
  `tower-cli` still treats a caller with `CLAUDE_CODE_SESSION_ID` or
  `CODEX_THREAD_ID` set as an agent; ssh does not forward them by default.

## Backend and transport boundaries

- `SessionKey` is opaque above `Backend`. The owning host resolves it to a pid
  at signal time. `LocalBackend` in `crates/cm-core/src/backend.rs` is shared
  with the server; gate operations by host, capability or connection state.
- Keep protocol changes additive with `#[serde(default)]`. v4 is intended as
  the last refusing bump; unknown frames decode to `Unknown` and are ignored.
- Wire paths use host-canonical `~` form through `cm_core::paths`; expand on
  receipt and collapse on return. Keep `$HOME` off the wire. Shell commands
  containing host paths use `paths::shell_quote_host_path`.
- Wrap ssh scripts with `login_shell_safe` (`/bin/sh -c '<script>'`), since the
  account's login shell may be fish. Its inner script may contain neither a
  single quote nor a backslash.

For window creation and attachment, also use the
[dashboard lifecycle rules](dashboard.md#window-identity-and-lifecycle): report
statuses, binding retirement and terminal identity affect session survival.
