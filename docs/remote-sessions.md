# Remote sessions in captain-miao — from libshpool to the TUI

Everything involved in the remote-session feature, bottom-up: the pty pool
(libshpool), the per-host daemon, the wire protocol, the ssh transport, the
dashboard's backend seam, the window/binding machinery, and finally every key
and pixel in the TUI that knows about hosts. Closes with what's actually left.

Code references are `path:line` in the captain-miao repo (current as of
2026-08-07). The design behind this revision came out of a multi-round review
(r3, 2026-08-06/07); the decisions it reached are recorded inline as "agreed in
review" / "adjudicated" marks. **As of 2026-08-07 all of it is implemented** —
this document describes the code as it stands, and §10 lists the two items that
remain open (end-to-end host verification, and the pool-engine ruling).

## 0. The shape in one screen

SSH hosts can select Tower in the Hosts panel while `TOWER_INTEGRATION=1` is
set. For those hosts the dashboard connects directly to the Tower daemon over
an SSH-forwarded Unix socket. Tower owns session lifecycle, resumable history,
recent launch directories, host metrics and Git. Miao queries the filesystem
for live directory suggestions and directory validation over the same SSH master. An
unavailable Tower leaves the session backend disconnected. Changing the
selection preserves existing workers in each pool.
The diagram below describes hosts served by the built-in backend.

```
user's machine (client)                      each session host (server)
┌────────────────────────────────┐           ┌───────────────────────────────────────┐
│ dashboard (ratatui TUI)        │           │ miao-server daemon (singleton) │
│                                │           │  ├─ protocol server (unix socket)      │
│  Backend[0] this machine ──────┼─in-proc──►│  │    ▲ same LocalBackend logic        │
│    (or a socket to its daemon) │           │  ├─ LocalBackend (server-core)         │
│  Backend[1] Remote("hostA") ───┼─socket───►│  ├─ sessions/ notify watcher           │
│  Backend[2] Remote("hostB")    │ (ssh -L)  │  └─ libshpool pty pool (thread)        │
│   each: mirror + conn task     │           │       └─ pool session "cm-…"           │
│                                │           │            └─ launcher ─── agent       │
│ Terminal (kitty/zellij ctl)    │           │                  ▲           └─ hooks ─┐│
│ WindowBindings (token→window)  │           │                  └── unix socket ──────┘│
└────────────────────────────────┘           │ ~/.local/state/captain-miao/            │
                                             │   sessions/{pid}.json  ← state truth    │
                                             │   session-flags.json   ← host-owned     │
                                             └───────────────────────────────────────┘
```

Two facts dictate this whole topology (§1):

- **Agent + launcher + hooks are an irreducible same-host triple.** The
  launcher spawns the agent and `wait`s on it, hooks reach the launcher over a
  Unix socket, and the launcher `notify`-watches the agent's transcript and
  session files. None of that crosses a network, so the triple always runs on
  the host where the session lives — unchanged whether that host is local or
  remote. The triple never knows it's remote (verified: `HostId` appears in
  cm-core outside `state.rs` only as `HostId::local()` default-fill).
- **The terminal is the user's machine.** Windows, tabs, focus, preview
  capture all happen where the dashboard runs. A remote session never owns a
  window; a *local window attaches to it*.

So a per-host **server** owns lifecycle + objective facts (session list,
resumables, spawn/kill, host-fs queries, per-session flags), and the **client**
owns everything visual (windows, selection, colors, layout). The load-bearing
principle: **locality is invisible above the backend seam** — app code branches
only on (1) the row's host, to route; (2) a reported capability; (3) connection
state.

Workspace split (`docs/crate-split.md`): `cm-core` (shared logic/types, no TUI,
no libshpool — cross-compiles), `captain-miao` (the dashboard TUI, whose binary
is `miao`), `miao-server` (the per-host daemon, the binary deployed to
Linux remotes), `miao-client` (thin local pool CLI: `list`/`attach`).

## 1. The foundation: libshpool and the pty pool

What makes a session *persistent* — surviving ssh drops, laptop sleep, and
dashboard restarts — is that it doesn't run in any terminal at all. It runs
under a **pty pool**: a daemon-held pseudo-terminal a client can attach to and
detach from at will, the same trick as tmux/screen, provided by
[libshpool](https://github.com/shell-pool/shpool) (v0.11) embedded **as a
library**.

- **Embedded, not shelled out.** captain-miao runs its own shpool daemon on a
  dedicated thread inside `miao-server` (`crates/cm-server/src/pty_pool.rs`),
  on its own private socket (`cm_core::state::pool_socket_path` — shared const
  with the client crate so the path can't drift), with a config file it
  authors. A user's standalone `shpool` install shares nothing with it.
- **Session semantics: `OpenSession` reserves, the first attach creates.** The
  server mints the pool name and writes a **reservation** —
  `state_dir()/pending-sessions/<name>.json`, holding the libshpool `--cmd`
  (the login-shell wrapper plus the launcher argv) and `--dir`. No pty and no
  launcher exist yet. The window the dashboard opens next runs
  `miao-server attach <name>`, which finds that record, *claims* it, and hands
  its `cmd`/`dir` to libshpool — whose `attach` creates the session when it
  doesn't exist. So the session is born with this terminal already on the far
  end. The command still runs under the **login shell wrapper** (`sh -lc`, plus
  a sane `TERM`/`COLORTERM`) because the pool strips the environment — PATH must
  be rebuilt the way a real login would (`crates/cm-server/src/server_pool.rs`;
  this fixed the original agent-not-found bug). `--dir` gets the **expanded**
  path: it's a chdir, not a shell word, so a host-canonical `~` would be a
  literal directory name (§3).

  **Why, and what it replaced.** Sessions used to be created *detached*
  (`attach --background --cmd`), which put the agent's TUI in front of a pty
  with nobody on the other end. Everything the TUI negotiates by *asking* the
  terminal — the kitty keyboard protocol's `CSI ? u`, truecolor probes,
  cursor-position round trips — went into the void, got no reply, and settled on
  the conservative fallbacks, **permanently**: shpool never re-negotiates on the
  app's behalf when a client later connects (tmux can, only because it
  implements the protocols itself). The reported symptom was Shift+Enter
  arriving as a bare CR — submit instead of newline — for the whole life of
  every pooled session. It also forced the environment to be *guessed* at create
  time, since libshpool applies the attach header's `TERM` and tty size only
  when it spawns the session's command. Creating from the first attach makes all
  of it fall out for free: real `TERM`, real window size, and queries answered by
  the terminal the user is looking at.

  Five properties to preserve:
  * **Claiming is the `remove_file`, not the read.** Only one unlinker wins, so
    two attaches racing a fresh name can't both decide they are the creator; the
    loser falls through to a plain reattach, which is the right handling for a
    session the winner is bringing up.
  * **Consume before creating, not after.** Holding the record for the session's
    lifetime would let a later attach (a steal, a second window) re-enter the
    create path and skip the stale-name guard. The cost — a crash between claim
    and create loses the reservation — is a reopen, which beats a reservation
    redeemable twice.
  * **The stale-name guard is skipped only on a claimed reservation.** That is
    the one case where "no live launcher owns this name" is correct rather than
    the resurrection hazard the guard exists for.
  * **It is host-local state, not wire protocol.** Reserving and attaching both
    happen inside `miao-server` on the pool's own host, so nothing about it
    reaches the dashboard — which is also what makes the change compatible in
    both directions: an old dashboard drives a new server fine (it just runs the
    attach argv, which now creates), and a new dashboard against an old server
    finds no reservation and plainly reattaches the session that server created
    eagerly. No protocol bump.
  * **Reservations are pruned when the daemon starts**, and any live launcher
    still carrying a `pool_session` is SIGTERM'd. The pool lives *in* that
    process, so a previous incarnation's names are unattachable (they carry
    the minting daemon's pid). Without the reap they keep running as orphans
    the dashboard still offers to attach — attach then refuses with
    `ATTACH_EXIT_STALE`. Launchers also watch the minting pid themselves and
    exit if it dies, covering the window before a replacement daemon starts
    and a SIGKILL that never ran `stop`.

  Two consequences. A window that never reaches its attach (ssh refused, the
  terminal failed to spawn it) now leaves **no session** rather than an agent
  running headless that nobody asked to keep — a window closed *after* the
  create still just detaches, as always. And a create failure surfaces in that
  held window rather than as the dashboard's "Launch failed:" line, since there
  is no server-side create whose stderr we could capture; what the reservation
  step can still refuse locally (a dead pool) it does.
- **The pty is born at the attaching client's size.** libshpool takes the tty
  size from the attach header, and the create *is* an attach now, so the agent's
  first paint is laid out for the real window. (A `--background` create had no
  client tty and fell back to libshpool's default `TtySize { rows: 24, cols: 80 }`
  — libshpool `src/attach.rs:246-250` — so every pooled session booted at 80×24
  and re-laid out on the first SIGWINCH.) After a detach the pty keeps its last
  attached size; resize is purely client-driven. `simple` restore (below) means
  no scrollback is ever replayed at a new width.
- **TERM comes from the attaching terminal, validated against the host's
  terminfo.** libshpool forwards the attach header's `TERM` into the session it
  spawns, and over `ssh -t` that is the dashboard's own terminal — so a kitty
  user's session now genuinely runs as `xterm-kitty` and TERM-sniffing features
  engage. The wrapper guards the one way that bites: `infocmp "$TERM"` must
  succeed, else it downgrades to `xterm-256color`. A host without kitty's
  terminfo entry (most servers — it ships with kitty, not with ncurses-base)
  would otherwise give every app in the session "unknown terminal type", which
  is far worse than under-reporting. An empty or `dumb` TERM is upgraded as
  before; `dumb` needs its own case precisely because ncurses *does* know it.

  This supersedes the old policy of pinning `xterm-256color` unconditionally,
  whose stated reason — "the session is created detached, so there is no
  attaching terminal to copy from" — stopped being true. Its *other* argument
  still stands and is why the `infocmp` guard exists rather than a bare
  passthrough: TERM is fixed for the session's life, so a later attach from a
  different terminal inherits whatever the first one was. That residual is
  accepted (the value is at worst as wrong as the old fixed one, and right in
  the common case where a session is watched from the terminal that opened it).
  Query-negotiated features are unaffected by any of this — the app enables them
  only if the live terminal replies, which is what create-on-first-attach fixed.
- **`COLORTERM=truecolor` is exported by the wrapper**, and has to be. 24-bit
  support is gated on `COLORTERM` by every library that detects it, and the pool
  strips it — so before this a pooled session rendered its whole UI in 256-color
  approximations of the colors a local one gets ("the color is kind of wrong").
  Note that create-on-first-attach does **not** fix this one the way it fixes
  TERM: libshpool forwards a hard-coded four (`TERM`, `DISPLAY`, `LANG`,
  `SSH_AUTH_SOCK`, plus anything in its own `forward_env` config —
  `src/attach.rs`), and `COLORTERM` is not among them, so the attaching
  terminal's value never arrives no matter who is attached. Verified: a client
  attaching with `COLORTERM=8bit` still lands in a session reading `truecolor`.
  Hard-coding is therefore the mechanism, not a shortcut, and it is safe rather
  than a guess: the dashboard refuses to start outside Kitty or zellij, and both
  are 24-bit, so every terminal that can ever attach supports it. Set only when
  empty, so a host publishing its own value through `/etc/environment` (which
  libshpool *does* load into the session) still wins. Pinned, along with the TERM rules above, by
  `the_wrapper_fixes_the_environment_libshpool_hands_it`, which reproduces
  libshpool's own handling — it `shell_words::split`s `--cmd` and execs the argv
  **directly**, no shell involved on its side (`daemon/server.rs`, the
  `header.cmd` branch) — so the test also pins that `join` → `split` round-trips.
  (The `{`/`}` ban is separate and still real: libshpool runs the string through
  its session-name *template* parser before that.)
- **Arbitrary host env vars reach the session through `[remote] inherit_env`.**
  The `COLORTERM` note above hard-codes one var because every attaching terminal
  supports it; a *secret* like `ANTHROPIC_API_KEY` can't be hard-coded, so it
  rides libshpool's `forward_env` instead. The dashboard threads each configured
  name to `miao-server attach` as a `--inherit-env <NAME>` flag; `run_attach`
  authors a per-session config carrying `forward_env = [names]` and passes it via
  `--config-file` (the attach path did not load a config before, so this is also
  the plumbing that makes `forward_env` reachable at all). libshpool then reads
  each value **live from the attach client's own environment** — which runs on
  the host, so it is the *host/container* env that is forwarded, not the
  laptop's — and injects it into the otherwise-scrubbed session. Opt-in and empty
  by default: forwarding a secret is deliberate. Three consequences follow from
  how libshpool implements it, none of them obvious from the config key:
  - **Only at session creation.** The forwarded values are baked into the env
    handed to the shell libshpool forks (`build_shell_env`, reached only from
    `spawn_subshell`); nothing injects into a shell that is already running. So
    changing `inherit_env` — or rotating a key — leaves every existing pooled
    session on the old value until it is killed and recreated. captain-miao
    therefore sends `--inherit-env` **only on the create path**
    (`RemoteBackend::open_session`) and never from `attach_plan`.
  - **The value is written to the host's disk, in cleartext, and on our path it
    is world-readable.** libshpool's daemon calls `populate_session_env_file` on
    *every* attach and writes each forwarded `NAME=VALUE` to
    `$SHPOOL_SESSION_DIR/forward.env` with a plain `fs::write`, mode `0644`.
    Whether anyone else can actually read it comes down to the `sessions/`
    directory above it, and that is where the sharp edge is: libshpool chmods
    that directory to `0700`, but it does so inside `link_ssh_auth_sock`
    (`daemon/server.rs`), which **returns early when the attach client has no
    `SSH_AUTH_SOCK`**. No agent socket, no chmod — the whole chain stays `0755`
    and the secret is readable by every local account on the host.

    A remote attach arrives with agent forwarding disabled, so the hardening
    never fires. Git and work tabs follow SSH configuration on independent
    connections, leaving attaches without `SSH_AUTH_SOCK`. A local
    desktop attach usually *does* have one and so lands `0700` — which makes this
    worse, not better: the protection is incidental, and it is absent precisely in the
    remote-container case this feature exists to serve.

    Verified rather than read: attaching with `--inherit-env CM_TEST_SECRET`
    and no `SSH_AUTH_SOCK` leaves `sessions/`, the session dir and
    `forward.env` at `0755/0755/0644` with the value in plain text; the same
    attach *with* an agent socket leaves `sessions/` at `0700`.

    Nothing cleans the file up — it survives the session and the daemon — and
    where `XDG_RUNTIME_DIR` is unset on the host (the common case for
    `ssh host cmd`) the path is `~/.local/run/shpool/…`, ordinary disk rather
    than a tmpfs, so it survives the reboot too. This is upstream behaviour and
    captain-miao cannot suppress it: the file is libshpool's own rendezvous for
    refreshing `DISPLAY`/`SSH_AUTH_SOCK` on reattach (it writes it and never
    reads it — sourcing it is left to the user's shell rc), and it was designed
    for paths, not secrets. **Treat any name listed here as disclosed to every
    local account on the host**, and prefer a host-side secret manager where
    that is not acceptable.
  - **Names are validated, and the check is a security boundary.** Each entry
    must match `[A-Za-z_][A-Za-z0-9_]*`, filtered at config load and again in
    `run_attach`. ssh joins the command words it is given with spaces and hands
    the result to the account's login shell, so an unchecked name in a shared or
    templated `config.toml` would be remote command execution on every
    configured host; and libshpool `return Err`s on a `forward_env` array it
    cannot parse rather than skipping it, so a name TOML cannot round-trip would
    fail the attach outright. Invalid entries are dropped with a warning, not
    escaped, and not fatal to the rest of the config.
- **OSC 52 (clipboard) works end-to-end.** libshpool's live relay is a
  transparent byte pipe — its source contains no OSC handling at all (the
  vterm engine exists only for the `screen`/`lines` restore buffer, unused in
  `simple` mode) — and ssh passes tty bytes verbatim, so a clipboard write
  from the agent reaches the attaching terminal intact. The only gate is that
  terminal's own policy: kitty's `clipboard_control` (writes allowed by
  default), or zellij's own OSC 52 handling for an attach running in a pane.
- **Codex image paste uses the existing input thread.** `PoolHooks::session_input`
  recognizes Ctrl+V (legacy, CSI-u and modifyOtherKeys), excluding bracketed text
  and terminal control strings. It resolves the pool's live launcher on that key
  and asks `AgentKind::clipboard_paste_encoder` whether input bridging applies.
  Codex receives a bracketed file URL, which its composer converts to an image
  attachment without submitting or replacing the draft. Other agents keep their
  key bytes. The same forwarded image-only clipboard socket supplies the bytes;
  no new wire frame or desktop clipboard is involved. Missing images or bridge
  failures preserve the original key. Fetches have a 30-second deadline and
  observe the input thread's stop flag, so detach cancels a stalled download.
  Distinct `0600` image files live under the launcher's `0700` runtime directory
  until launcher exit; the existing runtime sweep removes files left by a dead
  launcher. See `clipboard/input.rs`, `clipboard/shim.rs`, and `pty_pool.rs`.
- **Reattach restores live terminal modes, without replaying screen contents.**
  The pool still uses `simple` restore and sends SIGWINCH so the agent redraws.
  `PoolHooks::session_spool` replaces the empty upstream spool with a bounded
  `TerminalModes` parser. The existing PTY output thread feeds it every byte,
  including output while detached, and writes its restore buffer before any
  subsequent live output. No polling, sidecar, or additional PTY is involved.
  The small libshpool factory extension is pinned in `vendor/libshpool`;
  `PATCH.md` there records its maintenance points.

  Restoration selects the **currently active screen**, restores mouse tracking,
  alternate scrolling (1007), paste and focus reporting, application keypad,
  modifyOtherKeys, and both screens' independent kitty keyboard stacks. It
  preserves saved stack levels too: closing Codex's alternate-screen overlay
  must recover its primary-screen keyboard flags, and a nested pop must recover
  the previous level. This follows the
  [keyboard protocol's screen and stack rules](https://sw.kovidgoyal.net/kitty/keyboard-protocol/#progressive-enhancement).
  It also handles Grok's fullscreen/minimal switches after launch. The parser
  retains no text, clipboard contents, or graphics payloads. Its CSI prefix and
  stack depth are bounded; split CSI sequences survive a reattach, while an
  unfinished control string resumes as an ignored command. A synchronized
  frame is released so an idle application cannot leave the new window frozen.

  Both attach clients retain `ReattachPrime` as a **fallback for older pool
  daemons**, based on the launcher's `alt_screen` and `kitty_keyboard` fields.
  A new daemon replaces that guess with the live modes it observed. With an old
  daemon, the earlier limitations remain: launch-time snapshots miss later
  screen changes, and older Codex launchers did not record keyboard support.
  Installing a new attach client cannot add output history to an already
  running daemon; live restoration requires sessions created by the updated
  pool daemon.

  Attach cleanup clears both keyboard stacks and input modes, returns to the
  primary screen, and shows the cursor. `AttachTerminalGuard` registers a tty
  cleanup through `atexit` because libshpool calls `process::exit` from inside
  its relay, bypassing Rust destructors and the wrapper's normal return path.
  Background creates and redirected stdout do not receive cleanup escapes.
- **The pool has no keybindings** (`keybinding = []`, `pty_pool.rs`). libshpool
  scans every byte on the client→pty path for a chord and detaches on one,
  defaulting to `Ctrl-Space Ctrl-q`. captain-miao never chose that binding, it
  duplicates an escape hatch the dashboard already owns (`D`, `DetachRemote`),
  and it sits on a prefix an agent TUI may want. The empty list is the
  disabling form rather than `action = "noop"`, because the pump snips a
  matched sequence *before* dispatching the action — `noop` would still eat the
  keys — and because a partial match is buffered until the next byte
  disambiguates it, which delays a lone `Ctrl-Space` either way. Note the
  config file is passed with `--config-file`, which makes it the *only* one
  libshpool loads: a user's own `~/.config/shpool/config.toml` never reaches the
  pool, so it can't put the binding back (nor change anything else here).
- **One client at a time — with an explicit steal.** A pool session that
  already has a terminal attached declines a second attach; `--force` steals
  it instead (§10.2 — implemented). libshpool's attach client implements the
  whole steal: on a busy session it sends a `Detach` (kicking the other client,
  whose attach process simply exits — which that dashboard already handles as a
  detach-by-window-close) and retries the dial, up to 20×100ms (libshpool
  `src/attach.rs:158-200`). The session itself is undisturbed; detach is clean,
  nothing restarts.
- **Naming.** The daemon mints `cm-<agent>-<pid>-<seq>`
  (`server_pool.rs`) — the pool session name is also the session↔window
  *binding token* (§6).

The pool is why kill/detach have clean semantics: **detach** closes the local
window and touches nothing on the host — the launcher keeps running in its
pool pty; **kill** asks the launcher to terminate its agent and clean up the
session, pool session included.

## 2. The per-host daemon: `miao-server`

One persistent process per host, doing two jobs with one lifetime: it **hosts
the pool** and it **answers the protocol**. That coupling is deliberate — the
thing that owns pooled sessions and the thing that reports them can't disagree
about what exists.

- **Server-core = `LocalBackend`.** The daemon wraps the *same*
  `cm_core::backend::LocalBackend` struct the dashboard uses for this machine
  (`LocalBackend::new()`): reading state files, overlaying Codex sqlite
  titles, listing resumables, planning launches, host-fs queries — written
  once, so the in-process path and the wire path cannot drift. Both use
  `SessionFlagsStore` for flags and automatic follow-up transitions (§8).
  The daemon additionally injects the pool's live attached-bit probe (§10.2).
- **Lifecycle** (`server.rs`): self-daemonizing (`daemon ensure` double-forks +
  `setsid`, detaching from the ssh channel that started it — this is what
  survives disconnects); singleton via `flock(server.pid)` (the *lock* is the
  gate, not the pid file, so a dead daemon can never wedge it); idempotent to
  start; **auto-exits when idle** — the watchdog (30s ticks, `IDLE_GRACE` 300s)
  exits once there are **no pool sessions and no connected clients** for 5
  minutes, so the daemon dies shortly after the last session does. Both
  conditions matter: exiting while a client is still connected would just trip
  that client's reconnect loop into re-`ensure`-ing it (an exit/restart cycle —
  the very fact that `daemon ensure` runs on every connect is why exit must
  wait for the clients to leave), and the grace absorbs kill-and-reopen churn.
  The count is *pool* sessions only — a session running outside the pool never
  pins the daemon. CLI: `daemon ensure` (start + print socket path) /
  `print-path` / `status` / `stop [--force]`.
- **Two hardening items, both landed.** (1) The accept loop **logs and
  continues** rather than propagating: the daemon *is* the pool, so returning
  on one transient EMFILE would kill every session on the host. A failed accept
  backs off 200ms so a persistent fd exhaustion can't spin the loop hot.
  (2) **Recovery preserves sessions.** A 5s daemon-side check restores an
  accidentally unlinked control socket. `daemon ensure` waits up to 7s for
  the lock holder's sockets, then returns an error without signalling it.
  It can start a replacement only after acquiring the singleton lock; an
  unreachable live daemon requires an explicit stop to restart.

  Both daemon sockets now live in `state::daemon_dir()` (`state_dir()/run`),
  beside the state root's singleton lock. Previously, callers sharing the
  lock could compute different sockets from their `XDG_RUNTIME_DIR` values;
  the old recovery code treated each mismatch as a wedge and killed a healthy
  session-owning daemon. Fixed paths remove that ambiguity.

  **Migration** (`daemon_compat.rs`): while a legacy daemon holds the lock,
  `ensure` verifies that both old sockets' kernel peer PIDs match the recorded
  daemon, then publishes symlinks at the fixed paths (pool first, control last).
  Linux discovery reads the daemon's original runtime environment from procfs;
  if unavailable, it checks known legacy locations with the same owner checks.
  An occupied fixed path produces an error, preserving the old daemon. A later
  normal start replaces stale aliases with real sockets. No endpoint registry
  or forced migration restart is needed. All invoked server binaries must be
  updated: an old `ensure` still has the destructive recovery behavior.

  **`loginctl enable-linger` is a documented host requirement** — see
  `README.md`. On `KillUserProcesses=yes` distros the daemon is killed outright
  at logout and only linger prevents it.
- **Two sockets, easily confused:** the **control socket** (the protocol; what
  `daemon ensure` prints; what the dashboard forwards/dials) and the **pool
  socket** (libshpool's own; what `attach` and `cm-client list` dial). They
  live in the same fixed daemon directory but are distinct endpoints. A state
  root whose path exceeds the Unix socket limit is rejected before daemonizing;
  the filesystem hosting new sockets must support Unix sockets.
- **Watchers.** The daemon `notify`-watches `sessions/` plus Codex's title
  WAL, feeding a broadcast channel that drives the per-connection push stream.
  A `SetSessionFlags` also pokes that channel, so a flag another dashboard set
  reaches every subscriber as an ordinary `Delta`.
- **Snapshot = every state file.** `handle_conn`'s snapshot is just
  `LocalBackend::list_sessions()` — pooled or not. Sessions an on-server
  dashboard spawned into zellij panes therefore *appear* on the wire; the
  client hides them, since it can't attach to them (§9, §10.1).

Also in the crate: the `claude`/`codex`/`hook` launcher entrypoints (the same
`cm_core::launcher::run` the local binary uses — the triple inside the pool is
byte-for-byte the local triple), `attach` (proxies the pty via `libshpool::run`),
and `pty-daemon`. Headless — no terminal-emulator requirement.

## 3. The wire protocol (`crates/cm-core/src/protocol.rs`)

Length-prefixed JSON frames (4-byte BE length + serde JSON, 8 MiB inbound cap)
over a Unix socket. One connection per host carries two interleaved
conversations:

```
client → server                        server → client
─────────────────────────────────────  ─────────────────────────────────────────
Hello{client_version, protocol}        Welcome{server_version, protocol, host}
Subscribe                              Snapshot{sessions}         then push:
                                       Delta{state}  |  Removed{key}
ListResumable{req_id, limit}           Resumable{req_id, candidates, errors}
KillSession{req_id, key}               Killed{req_id, ok, error?}
OpenSession{req_id, spec}              Opened{req_id, session_name? | error?}
SetSessionFlags{req_id, key, flags}    FlagsSet{req_id, ok}
ListRecentDirs{req_id}                 RecentDirs{req_id, cwds}
ForgetRecentDir{req_id, cwd}           RecentDirForgotten{req_id, ok}
CompletePath{req_id, prefix}           PathCompletions{req_id, matches}
CheckDir{req_id, path}                 DirChecked{req_id, exists}
GetVitals{req_id}                      Vitals{req_id, vitals}
```

- `PROTOCOL_VERSION` = 4. Deltas are **per-session, full-state**: each
  connection diffs against what *it* last sent, so a late subscriber is correct
  from its own Snapshot on and the server keeps zero cross-connection state.
- **`Vitals` is pulled, not pushed** (`cm_core::vitals`). Utilisation is
  displayed in exactly one place — the hosts panel — which is open for seconds
  at a time, so a push would spend a frame per host per interval through hours
  in which nobody can see the answer. The dashboard asks **only while the panel
  is open** (`Backend::poll_vitals`, every 15s, self-throttled so the run loop
  can call it every pass), which also means nothing is measured, sent, or woken
  the rest of the time.

  Three consequences worth naming, because pulling moves work rather than
  removing it:
  * **The sampler still needs a cadence.** A CPU percentage is a *difference*
    between two readings of a monotonic counter, so on-demand sampling has to
    say what "now" means: `MAX_CPU_WINDOW` (60s) discards a previous reading too
    old to describe the present, and the daemon then takes a second reading
    200ms later to try to provide CPU on the first poll. This is best effort:
    macOS may return cached counters, and reads can fail or counters reset.
    Having a baseline does not guarantee a percentage. After one priming
    attempt the daemon returns the available metrics with CPU absent if
    necessary, rather than reporting a false 0% or waiting for more samples.
  * **The daemon caches for 10s**, deliberately shorter than the poll interval:
    a lone dashboard therefore gets a genuinely fresh probe every time it asks,
    while several watching one host collapse onto a single probe. The cache is
    daemon-wide — the one deliberate exception to the zero-cross-connection-state
    rule the session diff follows, and a safe one, since a sample is a fact
    about the host rather than about a client.
  * **A poll must be able to give up.** An older daemon *ignores* a frame it
    can't decode (§3 forward tolerance), so the answer to `GetVitals` there is
    silence; `request_within` puts a deadline on the wait, and the serve loop
    prunes the pending entries whose caller has gone. On the client the reply is
    deliberately **not** wired to the mirror's dirty flag: it changes no row, so
    it raises a redraw-only signal the run loop honours while the panel is
    open (§9).
- **Session identity is opaque.** `SessionKey` — minted by the owning backend,
  never parsed above the seam — is the only identifier on seam or wire, and the
  mirror is keyed by it. The **server re-resolves key → current pid from the
  live state file at signal time**, which is the fix that matters: kill used to
  be a blind `SIGTERM(child_pid)` on a pid the client sent, so a mirror lagging
  a session's exit plus OS pid reuse was a mis-kill hazard. An unknown key is
  refused rather than guessed at. Two sibling leaks closed with it:
  `backend_for` **errors** on an unknown host instead of falling back to
  `backends[0]` (a stale `HostId` used to silently target localhost), and the
  session-name index is kept **per host** rather than merged on bare pids
  (`App::index_for`) — the merge let a remote pid collide with a local one and
  hand a local row the remote's session id, which then flowed into restart,
  fork, and crash recovery.
- **Upgrade story.** v4 is intended as the **last refusing bump**: decoding is
  forward-tolerant — unknown frame variants decode to `Unknown` and are ignored,
  unknown fields are skipped, new fields must be additive with `#[serde(default)]`,
  and refusal happens only *below* `PROTOCOL_MIN` (`protocol_compatible`, pinned
  by test). A newer peer is fine in either direction, so later protocol changes
  stop stranding deployed daemons. The sharper half of the problem is
  mechanically unchanged: the daemon hosts the pool and pool children die with
  it (session leaders on its pty masters), so restarting it to upgrade still
  ends the sessions in `miao-server`'s pool. Tower workers have their own pool.

  What changed is that this is no longer the *user's* problem — `u` in the
  hosts panel (§9) upgrades a host and resumes what the restart ended, so the
  cost is a reconnect rather than lost work. Three properties are worth keeping
  straight, because they are what make that safe rather than merely convenient:
  * **Verification precedes the stop.** `upgrade_script` is the deploy script
    split at its `mv`, with `daemon stop --force` inserted between the halves
    under one `set -e` — so the host has run the new binary (`self-check`) and
    agreed its version before anything is ended. A payload it refuses costs a
    transfer and nothing else — and is followed by the next candidate, since
    the offer carries the ones it didn't choose (`UpgradeOffer::fallbacks`).
    Without that, the upgrade was the one provisioning path with no answer to a
    refusal: a single ssh, a single report, and a no-loader host left on its old
    server with the payload that works still sitting in the dashboard.
  * **Publishing follows the stop**, not merely accompanies it. `mv`-ing onto a
    live daemon's own path leaves its `/proc/<pid>/exe` reading `(deleted)`,
    and the launcher argv it bakes into reservations comes from `current_exe()`
    — so a session opened in that window would carry an unexecutable path.
  * **The host is held off the air across it** (an in-memory suspended set, not
    the persisted `disabled` flag). The reconnect backoff floors at 500ms, and
    a redial landing between the stop and the `mv` would run `daemon ensure`
    against the old binary still at the cache path and resurrect it — having
    killed every session for nothing.

  Splitting the pool into a separately-stable process (the `pty-daemon`
  entrypoint already exists) is still the fix for the mechanism itself, and is
  evaluated with the engine ruling (§10.2) — with per-session zellij/tmux
  servers it disappears. `u` makes the restart survivable; it does not make it
  unnecessary.
- **`$HOME` has left the wire.** The **host-canonical `~` form is the wire
  format itself** (`cm_core::paths`). The server collapses every path it
  returns (`~`-prefixed when under the host home, absolute otherwise) and
  expands `~` in every path it receives (`CompletePath` prefixes, `CheckDir`,
  `OpenSpec.cwd`); the daemon likewise collapses `LauncherState.cwd` before
  `Snapshot`/`Delta` (an overlay, like titles — the state file on disk stays
  absolute). The client is fully home-ignorant: what it displays *is* the wire
  string, and submit round-trips it back verbatim. The local backend applies
  the same collapse, so the two arms are indistinguishable — pinned by
  `local_backend_speaks_host_canonical_paths`. Two pleasant consequences:
  `RecentDirs.home` is *deleted* rather than relocated, and cwd-keyed client
  state (directory marks) is home-relative — the same repo path on two hosts
  shares its icon. Three hardenings the review asked for, all in place:
  * the wire form is a **single canonical spelling** — the server *always*
    collapses a path under home, so `~/abc` simply *is* that path's one
    identity, never an alternate of an absolute twin. The underlying assumption
    is explicit: **single-user servers**, one account, one home.
  * the collapse∘expand round trip is **property-tested** on both arms
    (`collapse_expand_round_trips_for_awkward_paths`), including the
    component-boundary case that a naive `starts_with` gets wrong (`/home/us`
    against a `/home/user` home).
  * the **shell landmine** is closed by construction: a `~` path spliced into a
    remote command line goes through `paths::shell_quote_host_path`, which
    emits `"$HOME"'/proj'` so the *remote* shell expands the tilde while the
    remainder stays quoted. Single-quoting it — the obvious thing — would make
    `cd '~/proj'` fail on every host.

## 4. Getting there: transports and the connection task

`RemoteBackend` (in `src/backend.rs`) owns a background **connection task**
per host; the dashboard thread never does socket I/O for reads. The task runs
the full sequence and re-runs it on every reconnect:

1. **Probe, then provision** —
   `ssh <target> 'echo $HOME; uname -sm; <version checks>; <digest marker>'`,
   then decide: a version-matching `miao-server` on PATH, else one at
   the cache path (`REMOTE_CACHE_REL`), else **deploy the one this dashboard
   carries**.

   The self-upload that died with the crate split is back, on a sounder
   footing: what it sends is a real `miao-server`, cross-built and
   embedded by `build.rs` in the same command that builds the dashboard, rather
   than the dashboard binary (which no longer links the pool and so wouldn't be
   a functional server). It streams into `cat` over the connection the probe just
   opened, and is `chmod`ed and **run on the host** before being moved into
   place — so a truncated transfer or a wrong-ABI payload never becomes the
   binary the next connect invokes. Ownership rule: **PATH is the user's, the
   cache path is ours** — a binary the user installed is never overwritten, and
   a digest marker beside ours distinguishes *this* build from a same-versioned
   one, which is what makes the dev loop work without a version bump. Full
   design in `docs/crate-split.md`.

   Where a deploy isn't possible — no payload for that arch, or a build that
   embedded none (the default) — the original story stands, **assume it's already
   there, verify, and fail loudly**, and it is loud: `provision_failure` turns a
   fall-back into a sentence (*"miao-server version mismatch (found
   0.3.1, need 0.4.0)"*, *"…not found (need 0.4.0); no payload for Linux
   riscv64 (this build carries x86_64-unknown-linux-gnu) — install it on the
   host"*, *"could not deploy miao-server: <what the host
   said>"*) that becomes the host's `ConnState::Failed` text and shows verbatim
   in the hosts panel. The advice describes actions available to an installed
   user, including installing a compatible server on the host.

   That text is **held across the retry**. The reconnect loop re-dials on a
   backoff, and storing `Connecting` at the top of each pass blinked the reason
   off and back once per tick — unreadable at 500ms, and worse, it read as a
   transient. A diagnosis now stands until an attempt concludes something else
   (`standing_failure` in `connection_task`), so the panel shows one steady
   sentence and the `⚠` stays lit.

   The probe carries one rider that isn't about the binary: **does this host
   have a terminfo entry for the dashboard's own `TERM`?** If not, the dashboard
   **asks** — on the same consent channel as the download, so it inherits the
   queueing, the 90s lapse, and the rule that every ambiguous outcome (no UI,
   Esc, quit, a timeout) declines. Deploying a server is what the user asked for
   by adding the host; writing into their `$HOME` is a side effect they didn't,
   and that is the line the prompt draws. A **decline is remembered without a
   deadline in a gate that is never cleared** — unlike the deploy's, which
   forgets once the host works. That asymmetry is the whole point: a host that
   connects perfectly well is exactly the host that would otherwise re-ask on
   every reconnect. A *failure* still uses the ordinary cooldown, since a full
   disk may not be true next week and the user did say yes.

   On a yes, the local entry is piped into the host's `tic` (`infocmp -x` →
   `tic -x -o ~/.terminfo`, the same stream-it-over-the-open-connection shape as
   the deploy, at a thousandth of the size) and the host is asked to resolve the
   name afterwards — tic's exit status says the file compiled, not that ncurses
   will find it.
   It belongs *here*, in provisioning, because it cannot help later: the pool
   wrapper rewrites an unresolvable `TERM` to `xterm-256color`, and libshpool
   fixes a session's environment when it **spawns** the command, so that rewrite
   is permanent for the session's life. Sessions already created keep what they
   were born with — the detail panel's `Terminfo` warning is what names those.
   Idempotent by construction (the next probe answers `yes`), never fatal (a
   host that won't take it still runs sessions, in `xterm-256color`), and asked
   only when there is something to ask: the probe reports `no` only if the host
   has both `infocmp` and `tic` to act on it with, and the name is sent only if
   it passes an `[A-Za-z0-9._+-]` allowlist — it is spliced into a script that
   `login_shell_safe` wraps in single quotes, so a `TERM` carrying a quote would
   be a command-injection seam out of an environment variable.
2. **Ensure** — `ssh <target> <exe> daemon ensure` → prints the control-socket
   path; idempotent. Its stderr becomes the `Failed` reason when the probe had
   nothing to say. A daemon with a vanished socket gets a full five-second
   socket-check interval plus two seconds of scheduling margin to rebind before
   `ensure` reports it unavailable. It never kills the lock holder; a successful
   rebind preserves its pool.
3. **Forward** — cancel any stale forward, then a **forward-only**
   `ssh -N -L <local>:<remote> <target>` child (`kill_on_drop`), under
   `ControlMaster=auto` + per-host `ControlPath` + `BatchMode` (key/agent auth
   only). Steps 1–3 ride one authenticated TCP connection.

   The shared master, provisioning and attach windows always use
   `ForwardAgent=no` and `-a`, even if SSH configuration enables forwarding.
   Work tabs and network Git RPCs follow `ForwardAgent` in SSH configuration
   and Advanced SSH options. There is no per-host application toggle; obsolete
   `forward_agent` fields in `hosts.json` are ignored. These connections use
   `ControlPath=none`, `ControlMaster=no`, and `ControlPersist=no`; they never
   join the shared master or background themselves. Authentication and routing
   options still apply, but session/multiplexing overrides and unrelated port
   forwards do not. Work tabs allocate a pty and retain forwarding for the life
   of that SSH connection, independently of the dashboard.

   For each network Git RPC, the dashboard evaluates the same connection options
   with `ssh -G`. A disabled agent skips opening another connection. A reported
   socket path is inconclusive: OpenSSH prints it even if `-a` has disabled
   forwarding, so the session itself determines whether an agent is available.
   A POSIX shell reports its home and `SSH_AUTH_SOCK`, then waits on
   dashboard-held stdin. If no agent is reported, this connection closes and
   Git uses the host's existing authentication. Otherwise the dashboard keeps
   the child alive only until the Git reply, timeout, cancellation or link loss.
   Configuration evaluation and connection setup share the RPC's deadline.

   `PrepareVcs` and `RunVcs` carry that socket in the additive `ssh_auth_sock`
   field, using host-canonical paths. The existing daemon receives the RPC over
   the normal host link and sets the socket only on network Git children. Its
   environment never changes, and confirmed plans retain the same daemon
   instance identity. Push preparation needs no agent. Pull preparation checks
   and fetches the remote branch with its own short SSH connection; forwarding
   closes before confirmation and a new connection supplies the confirmed run.
   An absent field preserves host authentication when no agent is forwarded or
   for direct socket transports. SSH config edits affect subsequent Git
   requests and new work tabs without replacing the backend. The remote account
   or root can still use the agent while it is forwarded; shortening its lifetime
   does not make an untrusted host safe.

   Clipboard setup runs independently after the protocol handshake. Its `-R`
   points the host's `~/.cache/captain-miao/clipboard.sock` at a private local
   relay, which copies bytes to the dashboard's shared `clipboard serve` child.
   Setup cancels the previously recorded forward before preparing the remote
   path (`mkdir -p` and `rm -f`) and installing the new destination. Failed or
   uncertain cancellation prevents rebinding; it does not delay session updates.
   The prep remains necessary because `streamlocal-forward@openssh.com` carries
   only a path: client-side `StreamLocalBindUnlink` is inert for `-R`, and a
   dropped link leaves a socket file that prevents the next bind. Control sockets
   live in a flat `cm-<uid>` dir to stay under the ~104-byte `sockaddr_un`
   limit. **Attach and `w`-shell windows now share that same ControlMaster**
   (`attach_argv`/`remote_shell_argv` both splice `ssh_common_opts`), so
   opening one skips authentication entirely — instant, no 2FA re-prompt. The
   deliberate cost is **shared fate**: OpenSSH multiplexes channels over the
   master's single TCP connection, so a master death detaches every attach
   window on that host at once. That's benign — the pooled sessions survive,
   and each window is one `Enter` to reattach (or comes back on its own via
   the auto-reattach sweep, §7).

   Before using the local SSH socket directory, verify it is a directory owned
   by this user, refuse a symlink, and enforce `0700`; errors stop setup. User
   forward controls resolve the dial's effective control path with `ssh -G`,
   then reuse that concrete endpoint without loading unrelated configured
   forwards. Clipboard cleanup remembers the resolved endpoint too, including
   after the host is removed or its SSH configuration changes. A private cleanup
   record contains only the random relay directory name, indexed by a digest of
   the endpoint; it reconstructs the old forward after a dashboard restart.
   Failed retirement stays recorded for later cleanup rather than being forgotten.
4. **Connect** — dial the local socket (with retry; the far end binds a beat
   later).
5. **Handshake** — `Hello ⇄ Welcome` → `Subscribe` → `Snapshot`. The server's
   version is kept for the hosts panel; a peer below `PROTOCOL_MIN` is refused
   with a `Failed` reason naming both versions. Hello/Welcome/Subscribe have a
   fifteen-second deadline; the host becomes Connected after they succeed.
   Optional user forwards reconcile independently of protocol serving, so their
   SSH control operations cannot delay session updates.
6. **Serve** until the link drops. On loss, mark the mirror stale and keep
   its rows for display. Tear down the tunnel child, mark the connection
   `Disconnected` or `Failed` and retry with 500ms to 30s backoff. Backoff
   resets after 20s of healthy service. A new `Snapshot` replaces the entire
   mirror, including when it is empty. The dashboard consumes the reconnect
   epoch for auto-reattach (§7) only after reading that snapshot.

   Connection loss is determined by the protocol stream. An SSH mux client can
   exit successfully while the shared ControlMaster continues forwarding;
   treating that child exit as a disconnect tears down a healthy connection
   and repeats the same mistake on every retry. The child is still reaped when
   it exits. Removing/replacing a backend cancels dialing and handshake as well
   as serving, even if an RPC worker retains a backend reference. Unsent requests
   whose callers have already timed out are discarded before transmission.

   Before an automatic retry, run a bounded remote `true` through the shared
   SSH connection. A successful command preserves the master: the daemon may
   be unavailable while attached terminals still work. A failed or timed-out
   command retires the master with `ssh -O exit` before dialing again. Local
   `ssh -O check` is insufficient; a stalled master can still return its PID.
   Checks and resets are serialized per SSH target so concurrent retries do
   not replace a connection another row just recovered.

   Resuming a host with the panel's `c` explicitly requests a fresh connection,
   awaiting master retirement before provisioning or forwarding. A failed
   retirement remains pending on the next retry. Dashboard startup preserves
   existing masters. Resetting a master disconnects every attached terminal
   sharing it, but does not stop the remote daemon or its pooled sessions.

Round-trip time is sampled from ordinary request traffic (`RemoteBackend::request`
times the oneshot) — there is deliberately **no `Ping` frame**: every reply is
already `req_id`-matched, so timing one is free.

On macOS, IOKit wake notifications and SystemConfiguration network changes
wake the reconnect task. A read-only `ListRecentDirs` RPC checks the existing
transport while the subscription keeps serving frames. This request is supported
by every compatible daemon; optional vitals support is not a health requirement.
The probe allows three seconds for Wi-Fi/VPN recovery. Success preserves the
connection; silence prompts a reconnect with the normal three-second SSH master
check, preserving attached terminals if that master still answers.
The master check stays serialized per target and rechecks before retiring a
master another host entry may have replaced. A wake event also interrupts retry
backoff and resets it to 500ms. Later failures resume exponential backoff.
The dashboard shows delayed recovery progress and removes it silently on
success. Direct local sockets ignore these network events.

While the probe or reconnect runs, the dashboard shows `↻ reconnecting` once
in the Sessions title and holds commands for cached rows in memory before
starting workers or hiding rows. A successful probe keeps the existing
subscription current. After link loss the replacement subscription must
deliver its snapshot first. Miao and Tower snapshots on a mixed host advance
independently.

The dashboard rechecks the original backend, session key, reservation and
session details before dispatch. Window operations resolve the current
binding, and an attach that would displace another client needs confirmation.
The queue holds up to 64 commands. Repeated requests for the same operation
coalesce, and a second flag toggle cancels the first. Retiring a backend or
exiting the dashboard discards its waiting commands. This queue only holds
commands that have yet to start. It never retries a mutation with an unknown
outcome.

Key decoupling: **the daemon and the tunnel have independent lifetimes.** A
dashboard disconnect/reconnect may replace the SSH master as described above;
the daemon and every pooled session in it persist. (This replaced the original
"server-inside-the-ssh-channel" model, whose lifetime was tied to one client —
the disconnect bug.)

The other transport is `Transport::LocalSocket` — dial a daemon socket **on
this same machine**, skipping steps 1–4. Local-only is part of its contract,
not an accident: it's the pooled-localhost transport (§10.1), so its attach
argv is a bare `miao-server attach <name>` with no ssh, and its `w`
shell is opened in process.

## 5. The dashboard side: the `Backend` seam

`Backend` = `Local(LocalHost) | Remote(RemoteBackend)`, and the surfaces are
congruent — every method exists on both, which is what makes rows from
different hosts indistinguishable to the app layer: `list_sessions`,
`list_resumable`, `kill_session`, `open_session`, `set_session_flags`,
`session_index`, `recent_dirs`, `complete_path`, `dir_exists`, `attach_plan`,
`shell_plan`, `capabilities`, `subscribe`, `host_id`, `conn_state`,
`daemon_version`, `latency`.

- **Reads are free.** `Remote::list_sessions` reads the in-memory mirror (the
  host's list as of the last push) — no round-trip ever. Round-trip methods
  queue a `PendingRequest` and block on a oneshot (`block_in_place`); against a
  `Disconnected`/`Failed` host they **fail fast** instead of hanging through
  the backoff.
- **Two round trips don't block the UI thread at all**, because their latency
  is the thing the user would feel: the resume list (`start_resume_load`, which
  is why the picker opens empty and fills in) and the kill (`start_kill`). Both
  run on a pool thread through an `Arc<RemoteBackend>` clone — which is why
  `Backend::Remote` holds one, a spawned task being unable to borrow the `App`
  that owns the backend — and deliver their answer back to the run loop over an
  unbounded channel it drains each tick.
- **A kill is optimistic**, and `presume_killed`/`unpresume_killed` are the seam
  for it: `Remote` hides the key from `list_sessions` (a `presumed_dead` set
  beside the mirror, never a write *to* the mirror — see §7), `Local` no-ops,
  since its own watcher reports successful teardown. `AlreadyGone` means the
  host has no such live session and keeps the hide. `Unreachable` and `Failed`
  restore it; `Failed` includes the cleanup error reported by the host. Direct
  local kills also run on a worker because app-server cleanup takes RPCs.
- **Open is a plan, not a boolean.** `open_session(OpenSpec{agent, cwd,
  resume?})` returns a `LaunchPlan`: `SpawnLocal{argv}` (the window IS the
  launcher, dashboard mints `--launch-id`) or `AttachRemote{argv,
  session_name}` (the daemon already started the launcher in the pool via
  `open_in_pool`; argv is `ssh -t <target> <exe> attach <name>`, or a bare
  `attach` under pooled-localhost). The client's open path is one line either
  way: spawn the argv, bind the window. `launch_agent` resolves the backend by
  host and executes the plan uniformly.
- **Change notification is behind the seam.** Every backend answers
  `subscribe()` with a `BackendEvents` handle: the local one is fed by a
  `notify` watcher **the backend owns** (`sessions/` plus each agent's
  `watch_paths()`), a remote one by its connection task's mirror pushes and
  connect/disconnect transitions. The run loop drains one handle per backend
  and has no filesystem knowledge of its own — so the answer to "does the
  dashboard watch that directory" is now *no, its local backend does*, and
  pooled-localhost gets there for free (that backend has no watcher to own).
  The handle is drained on the loop's existing tick rather than awaited,
  because the main loop is crossterm-poll-driven; that is exactly where the old
  fs-event drain sat, so nothing got slower.
- **Plans, not `Option`s.** `attach_plan(name, force)` and
  `shell_plan(cwd, shell_command)`
  return `Result`, so a host that can't do the thing *explains itself* instead
  of handing back a bare `None` the caller has to invent a message for.
  `shell_plan` answers `InProcess{cwd}` for this machine (including
  pooled-localhost, where the "remote" host is us) and `Spawn{argv}` for an ssh
  host. The optional command is a per-host dashboard preference, passed to
  the SSH plan without changing connection identity or the wire protocol.
  `capabilities()` reports `{pooled, shell}`, and app code asks *"does
  this host pool its sessions?"* rather than *"is this host local?"* — which is
  what makes `D` (detach) and the steal work identically under pooled-localhost.
- **One binding token.** `LauncherState::binding_token()` — `pool_session`
  when pooled, else `launch_id` — replaces the four sites that used to
  re-derive the choice from `host.is_local()` (window resolution, binding GC,
  binding re-seed, launch bind). Keyed on *pooled-ness*, not host, so a pooled
  local session takes the pool name like any other.

**Feature gating:** the *remote-hosts* half ships **off by default** behind the
`remote` cargo feature, whose runtime gate is the const `app::REMOTE_ENABLED` —
deliberately not `#[cfg]` scattered across ~240 remote references. It closes the
only two doors in: `App::dialled_identities` reading `hosts.json`, and the
`Space h` hosts panel. Both configurations compile and are tested.
Pooled-localhost is deliberately *not* behind it — it uses no ssh and has its
own config flag.

## 6. Sessions ↔ windows: one token mechanism

The dashboard owns every session↔window binding. The problem: at spawn time the
launcher's pid (the row's identity) doesn't exist yet, so bindings need a
correlation token minted *before* the process:

- **Direct-local**: the dashboard mints `--launch-id <uuid>` onto the spawn argv.
- **Pooled** (remote or local): the pool session name (`--pool-session cm-…`)
  *is* the token — the daemon mints it, `Opened`/`LaunchPlan` carry it back.

Both flow identically: the launcher echoes the token onto its state file
(`LauncherState.launch_id` / `.pool_session`), the dashboard records
`(host, token) → window_id` in `WindowBindings` (persisted to
`window-bindings.json`, re-seeded at startup, also read by the external `focus`
bell), and every window consumer resolves through one choke point,
`App::window_id_for_session`. A hand-launched, token-less session is the one
exception: its launcher self-reports its own window id and the resolver falls
back to that. Token-bearing launchers never touch the terminal — which is
exactly what lets them run headless in a pool.

`WindowBindings` also carries an **expected-attached** set, which deliberately
outlives the binding: `prune_dead` drops a binding when its window dies but
leaves the expectation, while an explicit `D` clears it. That one distinction —
"the link dropped" vs "you detached" — is the whole basis of auto-reattach (§7).

**The attach window reports its own end; the prune is the backstop.** Closing an
attach window is invisible to every change signal the dashboard has: the pooled
session keeps running untouched, so no state file moves and the host pushes no
delta — and neither Kitty nor zellij has a window-closed callback. Detection was
therefore a periodic `snapshot()` of the whole window tree, which is both a poll
and, on zellij, an expensive one (`list-panes`, ~20ms per pane).

So the attach command is **wrapped in a shell that reports its exit**
(`report_on_exit_argv` → `miao attach-exited` → a `DetachReport` sentinel in the
sessions dir → the dashboard's watcher → `App::apply_detach_reports`). The
mechanism is deliberately the same shape as the `focus` bell: a sentinel in a
directory already under `notify`, not a socket or a signal, because the reporter
runs from a dying window's trap — it must not block, must not need the dashboard
to be reachable, and must survive the dashboard being restarted between the write
and the read. Three properties earn it:

- **It covers every way an attach ends, not just a closed window.** The window
  closing SIGHUPs the wrapper (hence its own `HUP` trap, below), while an
  in-session shpool detach or a dropped ssh ends the attach process normally. The
  old snapshot only ever saw the first of the three; the other two left a bound
  row that was no longer attached to anything.
- **It is scoped to the exact question.** The binding asks "does *my* window
  still exist", which is local knowledge — no host round trip can answer it
  better, and the host's own `attached` bit answers a different question (see
  §10.2).
- **Each opening has its own ID.** The dashboard creates it before spawning the
  wrapper and saves it in the binding. An early report waits for the spawn to
  return the window ID. A matching report can retire a live binding or one
  recently pruned by the terminal snapshot. Explicit detach and reattach both
  revoke the old wrapper's claim. Legacy reports without an ID leave pruning
  to the snapshot.

**The wrapper also decides whether its window survives the attach.** A window
left behind is a corpse: it shows a dead session's last frame while the row reads
detached, and the next `Enter` opens a *second* window beside it. (A dead
ControlMaster does this to every attach window on the host at once.) But an
attach *refused on arrival* — the busy guard, a stale name, ssh auth — holds the
only copy of that error, since the dashboard never sees an attach's stderr; that
window has to stay, and the row gets a status line pointing at it.

**The terminal cannot be asked to do this half of it.** Spawning the window
`hold: true` was the first attempt and it is wrong on Kitty, whose `--hold` is
not a freeze: kitty rewrites the command to `kitten run-shell --shell=<login
shell> … -- <cmd>` and runs that shell once the command exits ("at a shell
prompt. The shell will be run after the launched command exits"). So every ended
attach became a live *local* shell wearing a session's title — a fish prompt
where an agent had been, arriving en masse the moment a laptop woke and every ssh
dropped at once. So the window is spawned `hold: false` and
`ATTACH_REPORT_SCRIPT` holds it itself, with a `read` behind a "press Enter to
close" line: uniform across all three backends, and unmistakably a dead window
rather than a shell.

`attach_window_is_spent` is the rule, pure and tested, over the wrapper's exit
status and how long the attach ran. The wrapper applies it to decide whether to
hold (it is passed `ATTACH_STARTUP_GRACE` rather than duplicating the number);
the dashboard applies it to the report, to decide whether to say "see its window"
and whether to close the window as a backstop — for an attach that ran unwrapped
(no resolvable reporter exe), or a backend that held it anyway:

| status | meaning | outcome |
| --- | --- | --- |
| `0` / absent | clean end, or a reporter that couldn't tell | spent → close |
| `129` / `130` / `143` | the window was torn down under the attach — `129` is the wrapper's own hangup (below), `130`/`143` the other signals it traps | spent → close |
| anything else | ambiguous | spent only past `ATTACH_STARTUP_GRACE` (10s) |

Both halves are load-bearing, and the signal row is spelled out rather than
written `>= 128` for one reason: **ssh exits 255 both for a mid-session drop and
for a failure to connect**, so the status cannot decide alone, and swallowing 255
into the signal case would close the window on every failed connection. Equally,
duration cannot decide alone — it would keep a window for every session detached
inside the grace.

**The two refusals captain-miao mints are answers, not just failures**
(`App::refused_attach`). A not-spent report normally means "the window is holding
a reason we don't have" — but `ATTACH_EXIT_BUSY` (43) and `ATTACH_EXIT_STALE`
(44) are our own codes and self-describing, so the dashboard names them in the
status line instead of pointing at a window the user watched open and close.

They are also worth more than a message. An attach is the only operation that
actually *takes* the pty's lock, so its refusal is a transaction's answer —
authoritative for the instant it happened — where any query about the same
session is a sample (§10.2). So each one corrects the row it came from: `43`
presumes the session attached, `44` presumes it killed, both reusing the
presumption machinery `X` already has. The host says the same thing a round trip
later — a refusal fires the pool's `on_busy` hook there, a dead session its
`Removed` — and that is what ends the presumption. Every other status keeps the
old text, because for those the window really is the only place the reason
exists.

**A window the user closed ends its session** — `[remote] on_window_close`,
default `close`, the same host RPC `X` makes. Closing a window by hand reads as
"I'm done with this", and the alternative leaves a pooled session running with
nothing on screen to show for it. `detach` opts out; either way the binding is
retired, since the policy decides the session's fate, never the window's.

Two guards keep that from eating sessions nobody meant to end, and both are the
same distinction the rest of this section turns on — *the attach ended* versus
*the window was taken away*:

- **Only status `129`** is a user close (`closed_by_the_user`) — and the wrapper
  reports it from **the SIGHUP it takes itself**, never from the attach's exit
  status. That indirection is the load-bearing part, because a terminal ends a
  window one of two ways. It may `killpg(SIGHUP)` the foreground group, which
  kills ssh with the signal and yields 129 of its own accord; or it may simply
  close the pty master, which by POSIX signals the *session leader* alone — the
  wrapper. An unsignalled ssh can exit **255** or keep waiting on its
  multiplexed connection. The wrapper passes the pane's stdin through to the
  client and uses the interruptible shell `wait` builtin. On HUP it stops the
  local client and reports 129. A wrapper passing `$?` through therefore read
  every deliberate close on that second route as a network failure and detached
  instead of closing, which is exactly the bug this rule exists to prevent.
  `trap 'stop 129' HUP` makes the two routes agree, and which one a given terminal
  picks stops mattering. ssh's 255 still covers a genuine dropped link and a
  failure to connect; `0` is an in-session detach or a steal; `130`/`143` arrive
  by routes that aren't a window closing. None of them end a session — the
  session is what *survived* the failure, and ending it would turn every flaky
  link and every laptop resume into lost work.
- **Only reports drained while the dashboard is running** (`ReportOrigin::Live`).
  A quitting terminal SIGHUPs every attach window on its way out and takes the
  dashboard — living in that same terminal — with it, so those reports are
  waiting at the next startup, wearing a status identical to a deliberate close.
  Acting on the startup backlog would end every session on the host because you
  quit kitty.
- **And the kill waits `CLOSE_ON_WINDOW_CLOSE_DELAY` (1s)** before going out,
  which closes the sliver the origin gate leaves: during a quit the dashboard is
  briefly *still live*, and its watcher can drain a report the instant before its
  own pty dies. It cannot outlive a second of that — no SIGHUP handler, and an
  `event::poll` that fails on a dead pty — so anything still waiting is dropped
  with it. The trade is deliberate: a dropped close leaves a session running,
  which `X` fixes in a keystroke, where the reverse ends every session on the
  host. Note this is the *only* guard that is a duration; it is here because the
  question ("is this terminal going away?") has no authoritative answer that
  survives the terminal going away.

For a new window closed before its first dashboard row, Miao checks the
connected backend's subscription directly. A legacy pool reservation has a
unique name for that daemon lifetime, so it can wait for the first launcher
key until the original 30-second launch confirmation deadline. Reattachment
or connection loss cancels the wait. Tower can resume another worker under
the same ID, so Miao only uses a Tower row the subscription already received.

Within those, closing a *tab* still closes the windows in it, so under `stacked`
one gesture ends every session sharing `miao:sessions`. That is the policy
working, not a bug, and the run loop says how many it closed.

**None of that second is on screen.** The row is presumed dead where the close is
*decided* — `apply_detach_reports`, as the kill is queued — not where the request
finally goes out, so `presume_killed` moves one step earlier than `X` makes it.
The guard is against a quitting terminal, not against a user who might change
their mind, and a dashboard that dies inside the delay drops the presumption and
the queued close together. A reattach begun during the delay restores the row
and cancels the kill before opening the new window. Left visible instead, that second was the whole of
what closing a remote window looked like: the binding is retired at the report,
so the row sank into the detached tier still wearing the pool's `attached = true`
— and detached-plus-attached is this dashboard's spelling of *another terminal
has this*, so a session on its way out spent its last second offering a steal.

**A detach lowers the bit its own attach raised**, for the same reason and by the
same seam (`Backend::presume_detached`). Where the session *stays* — `D`, or a
closed window under `on_window_close = "detach"` — there is no kill to hide the
row behind, so the stale bit is all the row has until the pool's
`on_client_disconnect` hook has crossed the link. The evidence is symmetric with
the refusal above: the pool is one client at a time, an attach is the only
operation that takes the pty's lock, and the client that just let go was ours. A
129 in particular is the terminal tearing our own window down, never a steal.

**The duration is the wrapper's, not the binding's.** The report carries
`held_secs`, measured in wall clock (`date`) around the attach, and the dashboard
prefers it to how long the binding lived — which is an `Instant`, i.e.
CLOCK_MONOTONIC, which does not advance while the machine is suspended. Reading
the binding, a laptop that slept through an eight-hour attach and woke to a dead
ssh judged it by the minutes it had been awake for: inside the grace, so filed as
a refusal, so the window stayed. That is the same event as the `--hold` fish
prompt above, and it wanted fixing in both places.

The script takes the exe, host, token, attach ID, grace and attach argv as **positional
parameters** — nothing is interpolated into it. The attach argv holds ssh options
and a session name, and splicing those into a script is how quoting bugs become
command injection. A `$d` latch keeps the EXIT/HUP pair from reporting twice.
With no resolvable `current_exe` there is nothing to report *with*, so `$e`
arrives empty and the report is skipped — but the wrapper still runs, because the
hold is its job too, and the backstop covers the missing report.

What no trap can cover is the terminal emulator being killed outright. So the
periodic prune stays — floored at `DETACH_PRUNE_MIN_INTERVAL`, now **60s**
because it is no longer the primary path, and still gated on `has_remote()` (a
purely local dashboard never snapshots for this at all).

**Evidence short-circuits the heartbeat.** For the cases the report can't reach,
the prune is also armed by the closest proxies available, each floored at
`EVIDENCE_PRUNE_MIN_INTERVAL` (2s, because focus events flap and every prune is a
`snapshot()`):

- **The dashboard regaining focus** — the move that *follows* closing a session
  window, and the moment a stale binding starts lying.
- **A preview capture that stopped answering** — a window that won't serve
  `get-text`/`dump-screen` is usually a window that no longer exists.
- **A failed focus** (`Enter` on the row), which is stronger: it snapshots *right
  there* rather than arming a later one, then finishes what the keypress asked
  for — see below.

None of these retires a binding by itself. One failed rc call, or one unreadable
window, is not proof the window is gone, and treating it as proof would strand a
live session as "detached"; only a real snapshot may prune (`prune_detached_from_tabs`).

**A failed focus re-decides and attaches, so `Enter` is one press.** Before, the
first press only reported "Focus failed" and the user pressed again once the
prune caught up. Now the arm snapshots inline, prunes, re-finds the row **by
identity** (the prune re-sorts the list — detachment is a sort key — so the
pre-focus index may belong to another session by then) and re-runs
`focus_or_attach`, which for a now-window-less pooled row attaches. A row that
still resolves to a window reports the original error instead: the failure was
transient, and retrying focus on the same id would only fail again.

**Retiring a binding must `mark_dirty()`.** `is_detached_row` feeds the sort, but
the visible order is cached against `mutation_version` — so a prune used to
re-icon the row (computed live at draw time) while leaving it in its old slot
until an unrelated reload bumped the version, and *nothing reloads* when an
attach window closes. Both binding mutations the dashboard makes outside a
reload — `record_window_binding` and `prune_detached_sessions` — invalidate it.

## 7. Lifecycle flows, condensed

One discovery path covers every host: **a launcher writes its state file;
whoever watches that host's `sessions/` dir picks it up.** The dashboard never
learns of a session from the spawn call — only from the state file arriving —
so sessions opened by another dashboard, or adopted after a restart, flow
through the identical path.

- **OPEN** (`o`/`O`, resume `r`): direct-local → spawn a window running the
  launcher; pooled → `OpenSession` RPC → `open_in_pool` (detached, no window) →
  spawn an attach window; bind `(host, name)`. The host records the cwd into
  its *own* recent list, so a mac path never pollutes a Linux box's picker.
- **RUN**: identical everywhere — hooks → launcher socket → state file;
  transcripts folded by the launcher. Local: the backend's watcher fires.
  Pooled/remote: daemon diffs vs last-sent → `Delta` push → mirror → dirty →
  debounced reload. Titles ride `LauncherState.name` at the source (Claude's
  launcher folds its rename; the daemon overlays Codex's sqlite title before
  push), so remote rows are titled with no extra RPC.
- **ATTACH** (`Enter` on a detached row): mirror row carries `pool_session` →
  `attach_plan` → spawn the attach window → bind → **focus immediately**, so
  the user watches the ssh progress in the window rather than a frozen
  dashboard. `Enter` on an already-bound row just focuses.
- **STEAL** (`Space s`): the same attach with `force`, behind a confirmation —
  skipped entirely when the host's attached-bit overlay says nobody is there.
- **ATTACH ALL** (`Space A`): the same attach, run over every detached row the
  attached-bit overlay reports free — the manual form of the auto-reattach
  below, and focus-less for the same reason. Held rows are skipped, never
  stolen: a steal takes someone else's terminal away, so it stays a per-session
  decision behind its own confirm.
- **AUTO-REATTACH**: after the new subscription snapshot, every remembered `(host, pool_session)`
  without a live window gets its attach window respawned into the current
  layout — without stealing the cursor, since a reconnect restoring five
  windows must not fight the user for focus. A laptop-sleep or broken-pipe
  reconnect thus restores the whole working set, while a `D`-detached session
  stays detached. `App::reattach_targets` is pure over bindings + rows, so the
  edge condition is unit-tested (a host's *first* sighting is the initial
  connect, not a reconnect).
  A laptop can sleep again between the sweep and the new window's first request.
  The clipboard-sharing Tower client (`backend/tower_clipboard.rs`) then waits
  up to 30 seconds of awake time for the forwarded socket. Its window stays
  bound, so the next sweep skips it. A link lost within `ATTACH_STARTUP_GRACE`
  of starting the terminal client is retried in place too, because the wrapper
  would otherwise hold the window as a refused attach.
- **DETACH** (`D`, or closing the attach window): close the local window, drop
  the binding *and the expectation*, send nothing to the host. The pooled
  session keeps running; the row stays, window-less, sorted into the detached
  tier; Enter re-attaches. The reload's `prune_detached_sessions` treats
  externally-closed windows the same way, minus the intent (gated on
  `has_remote()` + an interval floor).
- **KILL** (`X`): `KillSession{key}` → the host resolves the key to a live
  launcher and SIGTERMs it → launcher kills its native agent and removes its
  state file → `Removed` push → row gone. Later the session shows in that
  host's resumable list; resuming is OPEN with `resume: Some(…)`. Signalling
  the native agent directly is insufficient: an agent may catch SIGTERM without exiting.
  App-server Codex uses its acknowledged cleanup protocol before termination.

  **The row leaves at the keystroke, not at the `Removed`.** That whole chain is
  an ssh round trip plus a process teardown, and it used to run on the UI thread
  — so `X` froze the dashboard for its duration with the row it was killing
  still sitting there. `start_kill` now marks the key *presumed dead* before the
  request goes out (hidden from `Remote::list_sessions`) and makes the call from
  a pool thread. The same applies to the window-close policy below, which is the
  same RPC on a timer.

  Three things unwind a presumption, and the third is what makes it safe:
  the host's own `Removed` (it happened — drop the guess, and with it any chance
  of a recycled launcher pid inheriting the hide); a reconnect's `Snapshot` or a
  dropped link (a full account of the host supersedes every guess about it); and
  a **10s lapse**, after which the row simply comes back. The lapse is load-
  bearing because the presumption is *not* a write to the mirror: the server
  pushes only what changed, so a session that survived a kill it never heard
  about is one the host has no reason to re-send, and an edit to the mirror
  would leave nothing to correct against. An `Unreachable` reply — no answer at
  all — or a `Failed` cleanup reply withdraws it immediately rather than waiting
  the lapse out. A successful kill reply is not enough: the dashboard waits up
  to five more seconds for the session to disappear from the host's unfiltered
  snapshot. An optimistic hide or a stale mirror during disconnect does not
  count. If removal cannot be confirmed, the row returns with an error; this
  also catches older daemons that acknowledge a signal an agent survives.
  The terminal window is closed only after confirmed removal. Resume checks
  host ownership even while a row is optimistically hidden.
- **RESTART / FORK**: kill + reopen **on the row's own host** (fork with
  `fork = true`), landing in that host's pool and auto-attaching like any open.
  Restarts advance through a dashboard queue and account for completions;
  cleanup never holds the dashboard event loop. A pending restart owns its
  host/session pair so repeated commands cannot create competing replacements.
  Agents without a launcher handoff gate, including Claude, are reopened only
  after confirmed removal of their old session. Codex can open its replacement
  window earlier because its launcher waits for the old owner before acquiring
  the thread. A failed cleanup cannot start another Claude process. If opening
  the replacement fails after cleanup, the saved conversation can be resumed
  from the picker.

## 8. State: what lives where, who writes it

Three layers, strictly ordered by authority:

1. **Truth — the launcher's state file** (`sessions/{pid}.json` on the
   session's host). One writer, atomic rename. Killing the daemon, dashboard,
   or tunnel loses nothing; state lives with the session.
2. **Host-owned, alongside truth** — `session-flags.json`, a
   sidecar owned by `cm-core::session_flags::SessionFlagsStore`, shared by
   direct-local and daemon backends. Deliberately separate from the state
   file: that file has exactly one writer
   (its launcher), and flags are set by someone else entirely. Overlaid onto
   served rows like the Codex titles, updated by `SetSessionFlags` and automatic
   status transitions, and garbage-collected when launcher files disappear.
   The daemon observes transitions even without connected dashboards. Its shared
   store persists the last observed status beside each session's flags.
   Transactions use `session-flags.lock` and atomic replacement, so independent
   dashboards and the daemon cannot replay a completion or race an
   acknowledgement. Failed automatic writes retain the previous status for
   retry on the next wake or periodic check.
   A cleared flag is stored as an all-false **entry**, never by dropping the
   key. Served rows always carry flags, including all-false values; `None`
   means unavailable, such as an older peer or a failed read. Legacy flags
   migrate from `dashboard-overrides.json` only when no sidecar entry exists,
   so an acknowledged completion cannot be re-armed by an old preference file.
3. **Server — in-memory only, all rebuildable**: per-connection `last_sent`
   diff maps, `LocalBackend` caches, the pool's ptys (which live as long as
   the daemon), plus the host's persisted `recent-cwds.json`.
4. **Dashboard — projections + preferences**: mirrors and the host-stamped row
   list in memory; on disk `hosts.json` (targets, labels, colors, icons),
   `window-bindings.json`, `dashboard-overrides.json` (local pin ordering,
   keep-awake / default agent / default host / layout),
   `dashboard-sessions.json` (crash-recovery snapshot — direct-local
   by design, since a pooled session survives a dashboard crash on its own and
   "recovering" it would mean resuming a session that never stopped).

Identity is `(host, launcher_pid)` everywhere in the client; `HostId` is
stamped at reload (`#[serde(skip)]` — a host doesn't know what the client
calls it) so a remote pid can't collide with a local one.

**Multi-dashboard semantics**: several dashboards on one host are supported by
construction — each is just another subscriber, and now they agree on
pins/bells too (the flags sidecar, pushed as a `Delta` to every subscriber).
Shared mutable state lives in host-fs files. Flag transactions are locked,
preserving unrelated sessions' updates and observing status before applying an
explicit acknowledgement. Conflicting explicit edits to the same session still
use **last-writer-wins** semantics. Other preference files use atomic replacement
without writer coordination. Steal-attach is an action, not state.

### `config.toml` is per-machine, and the halves are not interchangeable

`cm_core::config::get()` resolves `$XDG_CONFIG_HOME/captain-miao/config.toml`
**on whatever machine the process runs on**, so a remote host with a deployed
`miao-server` has its own file, entirely separate from the dashboard's. Nothing
syncs them and neither side can see the other's. Which keys each machine
actually honours is decided by their read sites:

| Read at | Key | Machine that supplies it |
| --- | --- | --- |
| `cm-core/backend.rs` | `[launcher] max_recent_cwds` | the **host** (`LocalBackend` is the server-core) |
| `cm-core/launcher.rs` | `[launcher] approval_grace_secs` | the **host** (the launcher runs beside the agent) |
| `cm-core/config.rs::read_codex` | `[codex]` | the **execution host**, read fresh for launches and resume inventory |
| `cm-core/logging.rs` | `[debug]` | whichever machine the process is on |
| `src/backend/mod.rs` | `[remote] inherit_env` | the **dashboard** |

Everything else the dashboard parses — `[terminal]`, `[colors]`, `[ui]`,
`[keybinds]`, `[thresholds]`, `[polling]`, `[remote] on_window_close` — is
presentation or dashboard policy and is read only there.

The one that surprises people is `[remote] inherit_env`. The host is where the
environment variables it names actually live, so the host's `config.toml` is the
intuitive place to put it — and it does nothing there, with no error. The
dashboard is the only reader; the host learns the names as the `--inherit-env`
argv flag threaded over ssh, and `miao-server` consults no config of its own to
decide them. That is deliberate, and it is what makes the name validation in
`cm_core::config::is_valid_env_name` worth anything: one writer means one place
a name can enter, so there is no second path to also police.

`KillSession` carries an additive `cleanup` policy: `required` is the default
for older peers and is always used for restart; explicit Kill sends
`force_if_unavailable`. Under that policy the host also removes a Codex launcher
when its app-server is unreachable or reports that the selected thread is
missing. It first asks a capable launcher to kill and reap the TUI; older
launchers require signals followed by removal of their state and runtime files.
The shared app-server and saved conversation history are never deleted.

`Killed` replies may include an additive `error` field. Other rejected Codex
cleanup restores the dashboard's optimistic hide and preserves the
window binding. The host obtains acknowledgement from the owning launcher
through its private socket; only the launcher knows the session's selected
app-server endpoint. `ok: false` with no error retains its older meaning of
"already gone". Only a launcher writes its state; the host can remove that file
after forced termination. Cleanup runs in an independent task; its reply shares
the connection writer with subscription updates and other replies. A dedicated
reader retains partially received frames across those completions.

The Hosts panel always includes **localhost**, even without a local pool. Its
Codex editor writes this machine's `[codex]` section for direct-local and
built-in pooled launches. Tower daemon rows show the fixed app-server mode.
SSH Tower hosts query Codex history directly through Tower’s mode-aware
`conversation.list`. For pooled-localhost, the `tower_codex` field in
`ListResumable` and its reply selects and confirms inventory from the execution
host's Tower endpoint. Built-in remote rows use additive
`GetCodexConfig` / `SetCodexConfig` requests and a `CodexConfig` reply; endpoints
inside the reply use host-canonical `~` paths. Older servers that ignore these
requests show settings as unavailable. Mode changes affect new launches and
explicit restarts; each running launcher retains its selected mode. See
[Codex execution modes](codex-app-server.md) for the adapters and lifecycle.

## 9. The TUI surface — everything that operates on hosts

Deliberate principle: **the remote UX reuses the local keys; the row's host
decides what they mean**.

- **`Space h` — the hosts panel**: a list view, not a staged edit form. Each
  host shows live connection state (including the `Failed` reason verbatim),
  running/attached session counts, the daemon version from `Welcome`, its
  **CPU/memory/disk utilisation**, and a latency sample; its ssh/socket target sits
  on a dim second line.
  - **Utilisation is the host's own measurement**, asked for over the protocol
    while the panel is open (§3) rather than measured from here: only the host
    can answer for a socket transport, and an `ssh host uptime` per poll would
    be a process per poll per host reporting the *link's* view anyway. It sits
    beside the latency because the two together are the launch decision —
    reachable, and with room; and because the poll refreshes the latency sample
    too, the whole line goes live while it is being read. The three percentages
    precede the longer session/version annotations to stay visible in a narrow
    panel. At 80% they use the attention colour; at 90% the error colour, both
    bold (yellow and red by default). Disk is space used on the filesystem
    containing the host user's home, excluding privileged reserved space from
    usable capacity as `df` does. It measures capacity, not I/O activity. A
    border hint names the disk scope and both thresholds. Filesystem sampling
    runs on a blocking worker outside the host connection loop.
  - **Nothing on that line is ever a held number.** Utilisation and latency
    arrive together with a poll's answer and are dropped the moment they stop
    describing the present — the panel opening (the previous answer is from
    whenever it was last up, which a dim row has no way to say), or the link
    coming back. In their place a **braille spinner** turns, so an opening panel
    reads as *asking* rather than as a hole that fills in a round trip later,
    and the ask is re-armed with it so that wait is one round trip rather than
    the rest of the poll interval. A probe that comes back with nothing — a
    daemon too old to know the frame, a host that missed the deadline — ends the
    spin on `cpu/mem/disk unavailable` in the attention colour, which is the third
    state and the one that keeps the other two honest: a row says the figures
    are current, on their way, or not coming, and never nothing at all. (A host
    that *answers* with nothing to say — an OS we can't read — shows no figures
    rather than zeros; a partial answer shows `n/a` for missing metrics, including
    disk on older servers. Zeros on a utilisation display would read as a
    definitely-idle host. A disconnected one shows neither figures nor spinner,
    its row having already said `disconnected`.) Editing a
  row exposes label / target (`^t` toggles ssh↔socket) / **options** (below) /
  **icon** (`^e` opens the same searchable emoji picker as `Space i`). There is
  **no Save
  step**: adding a host persists and connects immediately — so its state
  animates live in the list — an edit applies when you commit the row, and `d`
  removes behind a confirmation. **A commit reconnects only the hosts it
  changed** (`App::reconcile_backends_from`): the panel's rows are matched
  against the live connections by `ConnIdentity` — the label and the transport
  argv, nothing else — so a host whose identity did not move keeps its
  connection task, its mirror, its rows and its reconnect epoch. Rebuilding the
  set wholesale, as this once did, meant one host's typo re-dialled every box
  and blanked every remote row for the seconds that took; an icon edit did the
  same. A `Failed` reason is **flattened and
  truncated** to its row (it quotes host output, so it carries newlines that
  would corrupt the row and a length no row can hold), with the whole text one
  key away.
  - **The row editor is a form, and moves like one.** It opens as its own card
    over the list — which goes dim under it, since every key belongs to the form
    while it is up, including the `j`/`k`/`d` that move and delete rows out
    there. Titled `Edit Host`, or `Add Host` on a row the edit created, because
    those are the two different things `Esc` does. It used to be a pane pinned
    under the list, which took eight of the panel's rows the moment you pressed
    `e` — so on a full list the hosts at the bottom (including, often, the one
    being edited) simply left the screen. Connection, Codex and Services now
    share one form, with all supported fields visible together when they fit.
    `Tab`/`S-Tab`, `↑`/`↓` and `^n`/`^p` walk its fields in both directions;
    `Alt+1/2/3` moves focus to a section without switching views. On a short
    terminal the form scrolls to the focused field or text cursor, while its
    contextual help stays pinned below the fields. The fields
    are `TextInput`s, the same widget behind every picker's query, so the
    readline keys, the arrows and Home/End work inside them and the cursor
    renders where it actually is. **`Enter` commits and `Esc` cancels**: the
    editor snapshots the row on the way in, so `Esc` restores what was there —
    and drops the row outright if the edit is what created it, since an empty
    row never became a host on disk and leaving it in the list would misstate
    what is configured. (The panel's no-Save-step rule is about the *panel*; a
    per-row cancel is what makes the commit meaningful.) From the list, `^e` and
    `^t` open the editor **on** the field they name — `e` always lands on Label,
    which put the emoji picker five keys from a row whose icon you wanted to
    change. Every other Ctrl-key in the list is inert rather than falling
    through to its plain letter: a stray `^d` must not reach the `d` confirm.
  - **`u` — upgrade this host's server** (§3 for the mechanism). Offered only
    on a row that has somewhere to go: the connection task re-asks
    `decide_provision` with the running daemon out of the picture, and only an
    `Upload` becomes an offer, so a host on a user's own PATH install (never
    overwritten) or already on our exact digest advertises nothing. The row
    wears `↑` when its connected server is older than the dashboard; details
    show the running version separately from an available update and its `u`
    shortcut. Without an upgrade offer, details explain that the server is
    older than the dashboard instead of advertising an unavailable action.
  - **Two refusals, and they are one rule seen twice.** The upgrade ends every
    session in `miao-server`'s pool and brings each one back as a window *here*, so it
    declines an upgrade if that pool has any **non-idle** session or any session **another
    client is attached to** — the first would lose work, the second would take
    a session from whoever is using it rather than hand it back. "Idle" is the
    restart-all whitelist (`Idle | Compacted`), deliberately not
    `SessionStatus::is_busy`: `Starting`, `WaitingForApproval` and
    `WaitingForDecision` all read as at-rest by that narrower test and are exactly
    what you would hate to have restarted. An *unreadable* attached bit is not
    evidence of a second client, matching the detached glyph's rule.
  - **The refusal uses the shared confirmation overlay** above the hosts
    panel, in acknowledgement mode. Closing it returns to the same panel;
    it never queues an upgrade.
  - **A failure drops the restore list.** `set -e` puts everything destructive
    downstream of the host's own verdict, so the common failures stopped
    nothing — and resuming a session that never died would fork it into a live
    duplicate. The residual case (stop succeeded, `mv` did not) loses the
    automatic restore, says so, and leaves those sessions in the resume picker,
    since a killed pool session's transcript on the host is untouched.
- **Port forwards** (`f` on an SSH host, or the host form's `Port forwards`
  summary) have their own list and draft editor. `a` adds, `Enter` edits,
  `Space` enables/disables, `y` duplicates, `d` deletes after confirmation,
  `i` imports ports or SSH forwarding arguments, and `r` retries failed rules.
  Pasting into the list opens the importer; newlines become spaces and never
  apply anything by themselves. The form supports local (`-L`), remote (`-R`),
  and SOCKS (`-D`) forwarding, defaults new listeners to `localhost`, and links
  the destination port to the listen port until the destination is edited.
  `Ctrl-r` switches between TCP fields and a raw SSH specification. Socket
  forwards and other specs the form cannot represent open in raw mode.
  - **Saved rules apply independently.** Escape cancels the current draft or
    leaves the list; it does not undo already applied rules. Unsaved general
    host edits must be saved or cancelled before opening the manager. Saving a
    forward updates the host form's original snapshot too, so cancelling that
    form cannot resurrect an old forwarding configuration.
  - **Three modules carry the behavior.** `ssh_forward` owns the persisted
    rules, lossless SSH argument extraction, TCP form conversion, import and
    listener validation. `app::port_forwards` owns interaction and drawing.
    `backend::forwards` owns the acknowledged operations, runtime status and
    connection lifetime. Forwarding rules are separate from `ConnIdentity`;
    changing them preserves the daemon tunnel, session mirror and attach links.
  - **The existing SSH master owns the listeners.** A serialized manager sends
    one `ssh -O forward` or `ssh -O cancel` per changed rule. Control commands
    suppress ssh_config and unrelated arguments, so cancelling a miao rule
    cannot also cancel a forward inherited from the user's SSH configuration.
    OpenSSH may exit zero after a refused cancellation: the manager checks the
    mux diagnostic as well as the exit status. A listener already absent is an
    acknowledged removal. Each request is bounded by the mux control timeout.
  - **Failures remain visible.** An online edit persists only after SSH accepts
    it. On rejection, the old desired rules remain and removed listeners are
    restored where possible; failed restoration is reported explicitly. A file
    write failure also attempts to restore the prior runtime configuration.
    Offline edits persist as `Waiting for host`, and reconnect retries enabled
    rules. A listener disabled offline reads `Waiting to disable` until its
    retirement succeeds; failed cleanup stays visible and retryable.
    `Listening` means SSH accepted the listener, not that the destination
    application is healthy. Automatic remote port allocation (`-R 0:…`) is
    rejected because cancelling it requires its allocated port; fixed-port and
    socket specifications remain available through the raw editor.
  - **Cleanup cannot overtake a replacement.** The manager remembers requested
    specs, including uncertain requests, and retires them when its backend ends.
    A per-spec ownership generation prevents late cleanup from an old backend
    cancelling listeners acquired by its replacement. Normal dashboard exit
    waits for listener cleanup before shutting down the async runtime.
  - **Legacy configuration migrates on read.** Glued or separate `-L`/`-R`/`-D`
    options become named, independently disabled rows in `hosts.json`. Specs
    retain their exact string; unknown SSH options and quoted argument values
    survive. Opening the panel alone writes nothing. The next explicit edit
    saves the additive `forwards` field. The clipboard bridge has its own grant
    lifecycle and is not an editable user row.
- **Advanced SSH options** retain ordinary connection arguments, with shell
  quoting but no shell expansion or execution. Machine identity, `ProxyJump`
  and `IdentityFile` normally belong in `~/.ssh/config`. Invalid quoting stays
  in the form with an error. Changing actual connection options still replaces
  the connection and, when necessary, retires the shared master so the new
  options take effect. Forward-only edits use the live manager instead.
- **The `Clipboard` field — offer this machine's clipboard to the host**
  (`clipboard` in `hosts.json`, off by default, `📋` on the row when on). What
  it buys is pasting a screenshot into an agent running somewhere else: the
  launcher shadows `xclip`/`wl-paste` on the agent's `PATH` with symlinks back to
  `miao-server`, and the shim asks *this* machine over the `-R` socket from §4.
  - **Per-host and off by default**, because the direction of the trust is
    unusual: every other remote feature sends the host what the user asked it to,
    and this one lets the host read something it did not. So the flag is a
    property of one host, and revoking it is the same `Space`.
  - **Revocation happens locally.** Disabling, suspending or deleting a host
    synchronously removes its relay socket and shuts down active relay streams,
    before attempting SSH cleanup. A stalled or surviving master can only reach
    a dead endpoint. Re-enabling creates a fresh random relay path; old forwards
    never regain access. Bytes already delivered cannot be withdrawn.
    Rows sharing the same master and remote clipboard listener share one grant:
    access ends when the last such row disables it. Independent hosts retain
    independent relays. Relay sockets are `0600` inside private directories;
    each relay handles one transfer at a time with a bounded lifetime and no
    whole-image buffering. Clipboard reads remain on the service's main thread.
  - **Replacement is serialized by listener.** Old cancellation completes before
    the remote socket is removed or a new destination is requested. Late cleanup
    skips listeners held by a live grant, and a retired backend cannot create a
    new relay even if an RPC worker still holds a reference to it.
  - **A field rather than a panel key**, which the first cut had. The plain
    letters in the list are things you do *to* a row — connect it, delete it,
    upgrade its server — and this is part of what the host **is**, like its
    options. A field also shows its own state: `[off]` is on screen the moment
    the editor opens, where a list key was discoverable only from the footer and
    could never say which way it was currently set.
  - **Images only, structurally.** The protocol's format token is a two-entry
    allowlist (`png`, `bmp`), compared and never interpolated, and the type reply
    only ever *names* image types — so there is no request a shim can send that
    returns the text on the user's clipboard, rather than a filter that has to
    keep getting it right.
  - **The server is the dashboard's own child**, supervised with a capped
    backoff, started when any non-suspended host wants it and stopped when the
    last one stops. It holds a `0600` socket under `runtime_dir()`, reads the
    clipboard on the process's main thread (`NSPasteboard` requires it), and dies
    with the dashboard through a held stdin pipe rather than a signal.
  - **Not reachable for pooled-localhost**, which is the one gap: that backend is
    synthesized from `[launcher] pooled`, not from `hosts.json`, so it has no row
    and no editor. The shim tries the local socket before the forwarded one, so
    the mechanism works there the moment the server is running for some *other*
    host's sake — there is simply no way to ask for it on its own.
- **`l` — the connection log** (per host, in the panel). The row gets one line
  for a failure whose reason is routinely a paragraph, and the *sequence* is
  what diagnoses: "probed the host, decided to deploy, the deploy came back with
  this" tells you what to fix where the surviving one-liner is a symptom. So
  every step of probe → decide → deploy → `daemon ensure` → forward → handshake
  writes a line, and anything the host said is quoted **whole**. Kept in memory
  per backend (`ConnLog`, capped at 200 lines so a week-long flap is bounded),
  oldest first, ages at seconds resolution — a whole connect attempt happens
  inside one minute, so the coarse `<1m` used elsewhere would label the entire
  story identically. Pager keys; any other key is swallowed rather than falling
  through to the list underneath. This is deliberately *not* the debug log: it
  is always on, needs no config flag, and holds only this host's connection
  story.
- **Header**: an **aggregate only** — a `☁` tally of three colored numbers,
  good (green) / failing (attention) / down-or-dialing (dim), sitting
  immediately right of the default-host indicator, since both answer "which
  machines am I working across" and read as one group. An **empty bucket is
  dropped, not printed as `0`**: all-healthy is a single green number, and a
  problem announces itself by a second number *appearing* beside it rather than
  by a zero quietly changing. Every host lands in exactly one bucket, so an
  all-zero tally means no remote hosts — which is what the whole pair (tally
  *and* default host) hides on, since naming a default is meaningless when
  localhost is the only host. All per-host detail lives one `Space h` away, so
  the header stays glanceable no matter how many hosts exist.
- **The table's trailing `loading sessions from …` line**: dim, unselectable,
  uncounted by the title, and present for exactly as long as some host has yet
  to report. Its job is to separate "no sessions there" from "not asked yet" —
  worst at startup, where an empty list looks like an answer — so it names the
  host while there is one to name and counts them when there are more (a list
  would outgrow the Name column). The wait ends at the first `Snapshot`.
  `Connected` indicates a completed handshake and subscription request
  (`Backend::awaiting_sessions`). Hosts with cached rows show the reconnect
  indicator instead. The header tally and hosts panel show failures.
- **Host icon**: a compact **emoji**. Per-host icons are configured in the panel
  exactly like the workdir marks, with a deterministic FNV-derived fallback so a
  host always has one. An icon rather than a name because it is a glance-level
  "which box is this?", and a name either truncates to noise or eats six cells.
  It shares the **workdir-icon column** rather than holding one of its own —
  `<host><workdir>`, the two glyphs adjacent — because both answer "where is
  this?" and read better as one glyph pair than as two columns a table apart;
  the freed width goes to the elastic last-prompt column. A local row that lives
  in another terminal instance claims no host half: it took `⧉` there until that
  glyph was dropped, because running two dashboards in two terminals at once is
  rare enough not to earn a slot in every row — and because `⧉` was the column's
  one non-emoji, from a Unicode block monospace fonts routinely skip, so Ghostty
  drew a missing-glyph box beside every session. The state still reads three
  ways without it: the row is dimmed, the preview names the instance, and so
  does the detail panel.

  Its half of the column is **reserved by the layout, not by the content**: the
  wide layout always holds it, whether or not any host is federated. Showing it
  only when something needed it made the column — and every column right of it —
  move the moment a host connected. Both halves are a fixed `ICON_SLOT_WIDTH`, and
  that same constant is the cap the icon editors enforce, so a legal icon always
  fits the column it is drawn in.
  A host carries no configurable **colour**: it said the same thing the emoji
  says, less well, so the field is gone from the panel and ignored in
  `hosts.json`.
- **`Enter`** — the focus-or-attach decision, in order: foreign-terminal local
  row → error; a row with a resolvable window → focus; a pooled row without one
  → spawn the attach window and focus it at once — an explicit `focus_window`
  after the spawn, since an attach spawn is `take_focus: false` on both backends
  (it must not yank the client mid-creation) and would otherwise leave the
  session running unseen in the background; auto-reattach passes `focus: false`,
  because a reconnect can restore five windows at once. A focus that *fails* re-enters
  the same decision after pruning the dead binding, so a stale binding costs no
  second press (§5). Because the attach runs inline in the run loop — planning
  the argv, spawning a window, waiting on the terminal backend — it paints an
  **"Attaching…" overlay** in the pre-action frame; otherwise the only feedback
  for the whole round trip is a frozen dashboard, which reads as a dead key and
  invites exactly the second press this is removing. There is no fourth case:
  **non-attachable remote rows are filtered out at reload**
  (`is_actionable_row`). Challenged in the first-principles review (an
  attention state on a hidden row goes invisible remotely) and reaffirmed: *the
  dashboard is for actionable sessions* — a row this dashboard can neither
  attach nor act on doesn't earn a slot, the hosts panel's session count keeps
  them countable, and the host's own dashboard remains their surface. (If this
  ever needs softening, the recorded refinement is: hide *unless* the row has
  an attention state.)
- **Detached sessions**: a pooled row with no bound window gets its own icon
  (joining the pinned/follow-up set) and its own sort tier at the very
  **bottom** — it's running somewhere else, so it shouldn't compete for the eye
  with what's in front of you. Detachment is the **first sort key**: no status
  lifts a row out of the tier, not a follow-up bell and not a live approval or
  decision prompt. Those are urgent, but urgent *elsewhere* — nothing there can
  be answered until you attach, so seating it above the sessions on this screen
  buries the work you can actually do now, and `follow_up` is auto-armed on
  every Active→Idle, so a detached session that merely finished a turn would
  homestead the attention block. The single exception is an explicit **pin**:
  `p` is the user naming that row, not the dashboard inferring. (A detached row
  remains a valid `s` jump target either way: `s` is an explicit "take me to
  what wants me", the tier is only about where a row sits at rest.) The preview
  panel names the case rather than showing
  `(loading…)` for a fetch that will never arrive — there is no local window to
  capture. New / resumed / forked sessions auto-attach on create.
  - **Free vs. held by another client** is a split in the *glyph*, not in the
    tier: `🙈` for a pty nobody holds, `👀` for one another terminal is attached
    to (the host's attached-bit overlay, §10.2). The distinction is worth
    drawing because `Enter` differs — a free row attaches, a held one needs the
    steal, which the preview panel spells out by its live binding. It is
    deliberately *not* a second sort tier: a row is out of sight either way, and
    the order has no business flapping on another client's comings and goings.
    An **unknown** bit (the pool couldn't be read) draws as free — an unreadable
    pool must not put every row behind an implied steal, matching how the steal
    confirm treats unknown.
- **`o`** on a row opens another session on *that row's host + cwd*, not
  locally. With nothing selected it targets the default host.
- **The workdir picker is host-aware and cache-first.** `Ctrl-h` cycles the
  host this launch opens on; switching re-seeds from a **per-host cache**
  (seeded on first use, invalidated when a launch records a cwd there), so a
  host switch renders instantly rather than paying an RTT. Path completion
  (`Tab`) is a live filesystem read by nature and does cross the wire;
  validation happens only at submit. The governing rule: **never put a round
  trip between a keystroke and its echo.** Everything the picker handles is in
  the host-canonical `~` form, so what's shown is what's submitted and no
  machine's `$HOME` is involved.
- **The first host in `Space h` is the default**. `J`/`K` moves the
  selected host down/up, including the permanent localhost row; the selection
  follows it. Reordering saves immediately without reconnecting hosts. The
  order is stored as `prefs.host_order` in `dashboard-overrides.json`, with
  `"local"` representing localhost; `hosts.json` still contains only remotes.
  `O`, a bare `o`, and `r` target the first host; `o` on a row and a fork keep
  that session's host. `Ctrl-h` in either picker cycles enabled hosts in panel
  order. Suspending the default falls back to localhost; a temporarily
  unreachable default retains its selection. Removing a host promotes the
  next row. Without a saved order, localhost comes first, followed by remotes
  in file order. Unknown labels are skipped and new hosts appended. An older
  saved `default_host` migrates to the front once, unless an explicit order
  already exists. Custom `default_host` key bindings now open the Hosts panel.
- **`r` resume** lists **one host at a time**, named in the picker title, with
  in-picker `Ctrl-h` to switch. This replaced the cross-host union, whose scope
  was implicit and whose cost scaled with the host count. With that, **`b` (the
  cross-host browser) is gone**: the table covers running and `r` covers
  resumable. A cross-host search can come back if it's actually missed.
- **`D` detach** — a *pooled* concept (close the attach window, keep the
  session; contrast `X` kill), keyed on the capability rather than on locality
  so it works under pooled-localhost too.
- **`Space s` steal** — attach, kicking whatever client holds the session,
  behind a confirmation. Skipped when the host's attached-bit overlay says the
  session is free. Hidden from `?` when no host pools its sessions.
- **`Space A` attach-all** — one window per free detached row, no confirm: it
  only opens windows onto sessions already running, `D` puts any of them back,
  and it is what the reconnect sweep does unprompted. Held rows are skipped and
  counted in the status, so a partial batch doesn't read as a whole one. Hidden
  from `?` alongside the steal.
- **`w` work tab** — `shell_plan` decides: an in-process shell for this
  machine, an `ssh -t <host>` tab that cds into the session's cwd for a remote.
- **Fork and restart** work on any host.
- **Preferences**: pins/follow-ups for all rows are stored on their owning
  **host** (§8) and adopted onto `App.flags` at reload, so every
  dashboard attached to that host — and a phone-ssh user on the box — sees the
  same ones, and they survive a dashboard restart. `pin_seq` stays client-side:
  pin *ordering* is presentation, persisted for local rows in
  `dashboard-overrides.json`. The shared `SessionFlagsStore` performs automatic
  follow-up arm/clear for both direct-local and daemon backends. The daemon
  observes it without subscribers, so work completed while disconnected is
  flagged before a dashboard reconnects. Explicit focus-clears and `i` toggles
  also go through the backend; the dashboard has no automatic transition or
  flag persistence policy.

### How mixed is remote support with the rest of the code?

Audited 2026-07-31 (pre-implementation): **~3,600 lines (~13% of the ~24k
non-test workspace) are remote-only, almost all quarantined** — cm-server,
cm-client, `protocol.rs`, ~90% of `src/backend.rs`, the hosts popup. What leaked
into general dashboard code was **~35 `is_local()` branch sites**. This round
cut into that directly: `capabilities()`, `binding_token()`, `shell_plan`, and
`is_direct_local` replaced the branches that were asking about *locality* when
they meant *pooled-ness* or *in-process-ness*, and the `backend_for` fallback —
the one correctness-grade leak — is now an error. **Still zero remote awareness
in the launcher, hooks, agents, and terminal subsystems.** The seam is real, not
decorative.

## 10. What's left

### 10.1 Pooled localhost — implemented, opt-in

**The gap it closes.** Run the dashboard *on* a Linux server under the zellij
backend; its sessions live as zellij floating panes. Connect from a laptop: the
rows appear (the daemon's Snapshot is every state file, pooled or not) but there
is nothing to attach to, because attachability is keyed on
`LauncherState.pool_session` and only `open_in_pool` writes it. Not a bug so
much as the two spawn paths having different persistence stories.

*Rejected bridges, for the record:* attaching via zellij itself
(`ssh -t host zellij attach`) works as a manual stopgap but is probe-verified
wrong to build on — the smallest attached client dictates *everyone's* grid (a
100×30 laptop window shrank the seat's panes to 28 rows), granularity is
whole-session, and zellij attributes CLI actions to the last-typing client, so
scripted post-attach `focus-pane-id` calls are racy. Late adoption into the pool
is impossible: libshpool's only session-creating operation is attach, and
re-homing a live pty across processes is reptyr-style ptrace surgery.

**The end state, now built: two permanent modes, by machine role.**

* **Laptops run direct-local** (the default). Nobody remotes into a laptop, so
  the pool buys no persistence there — only an extra hop, no scrollback replay,
  and single-attach. The attach gap is *accepted* for this population, which is
  never served remotely.
* **Dev servers run pooled-local** (`[launcher] pooled = true`), because they
  have two kinds of consumer needing the *same* attachable sessions: a laptop
  dashboard over the protocol, and a phone-ssh user with no local dashboard at
  all, who sshs in and runs captain-miao inside a zellij session on the server —
  whose panes are then just `miao-server attach` clients into the pool.

Mechanically: `build_backends_from_config` makes `backends[0]` a `RemoteBackend`
over `Transport::LocalSocket` to this host's own daemon, **replacing**
`Backend::local()` (never adding alongside — `collect_sessions` doesn't dedup
and both read the same `sessions/` dir), after bootstrapping the daemon with an
idempotent `daemon ensure`. Its `HostId` is the hostname, since `"local"` is
reserved and `is_local()` gates behaviour a pooled session genuinely doesn't
want; `w` gets an `InProcess` shell plan; and every capability-keyed affordance
(`D`, the steal, the detached tier) starts working on this machine. A missing
`miao-server` logs and falls back to direct-local rather than starting
empty. Migrating already-running pane sessions needs no code: kill + resume
lands them in the pool.

Costs, unchanged from the analysis: one extra process hop per pane, no
scrollback replay on reattach, and single-attach until you steal.

**The third case: a direct-local dashboard looking at pooled rows.** The two
modes above are about how a machine's *own* dashboard launches sessions, and the
laptop rationale assumed nobody remotes into a laptop. That assumption is not
enforced: a machine running direct-local can still have a daemon, and the moment
a remote client launches into it those sessions are pooled and their state files
land in the same `sessions/` dir this dashboard reads. The rows therefore appear
— `is_actionable_row` passes everything on this machine — and every attach
affordance used to dead-end on them, because attachability was keyed on the
*host's* `BackendCaps::pooled` rather than on the row's own `pool_session`.

Pooled-ness is a property of the session, not of the host, and the seam now says
so. `Backend::Local`'s `attach_plan` builds the same socket-shaped argv
pooled-localhost uses (`<exe> attach [--force] <name>`, no ssh hop). `D`, the
steal and the help list key on the row, and `window_process_pid` now requires the
*row* to be unpooled as well as the host — a pooled launcher pid on this machine
is live and local and belongs to something that is not the window.

**Which binary runs the attach: ask the pool name.** A pool session is
`cm-<agent>-<daemon-pid>-<seq>`, and that pid is not decoration — the pool lives
*inside* that process, so the daemon it names is the one holding the pty,
minting the names, and writing the state files the attach guards read back.
`/proc/<pid>/exe` is therefore not a good guess at the right binary; it is the
right binary, by construction. (Run through the same `(deleted)` strip
`reporter_exe` uses: `/proc/<pid>/exe` names the running *inode*, and an upgrade
lands on a fresh one by design.)

Searching for `miao-client`/`miao-server` beside the dashboard and then on
`PATH` remains as a fallback for the cases where nothing better exists — a
hand-set `--pool-session` encodes no pid, and `/proc` is Linux's — and it is
labelled a guess because a stale one is what put the resolution in this shape. A
dev tree had a current `miao` and a nine-day-old `miao-server` beside it (cargo
rebuilds what you ask for, not the workspace), so "the binaries install
together" — true of an install, false of `target/` — ran a daemon predating an
agent backend. Its `LauncherState` no longer parsed, and
`read_all_launcher_states` **skips a row it cannot parse**, so every session
vanished at once and the stale-name guard refused a live session while blaming
the session. Nothing in the message pointed at the binary; reading the daemon's
own `/proc` entry leaves nothing to point at.

`BackendCaps::pooled` keeps its host-level meaning and its host-level callers:
whether a kill is a round trip worth being optimistic about, whether
`launcher_pid` names a process in *this* table. What it stopped being is the
answer to "can I attach to this row".

**The attached bit, for a backend that talks to no daemon.** Every other field
on a row is written to a file by the launcher and read straight back; `attached`
is written nowhere at all. It lives in the daemon's memory, maintained from the
pool's hooks (§10.2), and reaches a dashboard only over the protocol — so a
direct-local backend reading only files had to leave it `None`, and `None` means
*unknown*, which the UI resolves to "free to take". Every pooled row on this
machine looked available whether or not someone was working in it.

`PoolWatch` closes that: the local backend holds a subscription to this
machine's own daemon and overlays the bit onto the rows it reads, joining on
`pool_session` — the one token both sides carry. Three properties are what make
it the right shape rather than merely a working one:

* **Subscribed, not sampled**, for the reason §10.2 already ruled on. libshpool
  keeps no attached flag (its `List` reconstructs one by `try_lock`ing the
  session mutex), so a poll both samples a lock that is only ever held in
  passing and misses the transitions entirely — an attach or a detach touches
  nothing under `sessions/`, so the notify watcher never fires for one. The
  daemon's hooks push, and `wake_subscribers` is what carries them.
* **Nothing but the bit.** The daemon's `Snapshot` is every state file, pooled
  or not, and this backend already reads all of them itself; folding the rest of
  the mirror in would be the row duplication that keeps pooled-localhost from
  simply being *added* to a direct-local dashboard. Unpooled rows are dropped on
  arrival, and a delta that moves nothing we track raises no wake.
* **Started on first sight of a pooled row**, not at `subscribe`. A laptop —
  the population direct-local exists for — never has one, so it never opens the
  socket at all. The gate is also self-healing in the direction that matters: a
  daemon that starts later announces itself through a state file, which the
  notify watcher already wakes on.

No daemon is a normal state rather than a failure. An empty map reads as
*unknown* — never as free — which puts the UI exactly where it was before this
existed, with `ATTACH_EXIT_BUSY` and `refused_attach` as the fallback. The watch
retries with the same backoff a remote host gets.

The one thing it deliberately does **not** carry is a presumption layer.
`RemoteBackend::presumed_attached` exists to hold an answer the dashboard has
already proved through the length of an ssh round trip; here the correcting
`Delta` arrives on the same wake as the attach that provoked it, so
`presume_attached` / `presume_detached` stay no-ops on this backend — a
statement about distance, not about capability.

### 10.2 Steal-attach — implemented; the engine ruling is still open

`--force` is threaded through `miao-server attach` (into libshpool's
attach subargs, bypassing only the *busy* half of the pre-guard — the
stale-name/resurrection guard is never forceable, since attaching to a dead name
would silently mint a bare login shell wearing it) and through
`miao-client attach`. In the TUI it's `Space s` behind a confirmation,
and the daemon overlays the pool's attached bit onto the rows it serves
(`LauncherState.attached`, exactly like the Codex title overlay) so the UI can
tell whether anyone is actually there and skip the confirm when nobody is.

**The bit is pushed by libshpool's hooks, not sampled** (`pty_pool::PoolHooks`,
feeding `ATTACHED`). It has to be. libshpool keeps no attached flag: its `List`
reconstructs one by `try_lock`ing the session's `SessionInner`, the mutex the
attach path holds for exactly as long as a client is attached. So every query is
a *sample*, stale the moment it is read — a detach and a re-attach either side of
the round trip both answer truthfully and disagree — whereas the hooks fire in
the daemon's own causal order. The hooks also carry the **wake**: an attach or a
detach touches nothing under `sessions/`, so before this the notify watch never
fired for one and the bit reached other dashboards only when some unrelated
session happened to write state. Idle rows were the worst case, and idle rows are
what the steal confirm and the reconnect sweep act on. No seeding is needed —
the pool is a thread of the daemon's own process, so a daemon only now starting
hosts no sessions and the hooks have seen every one that can exist.

The attach client's busy pre-check runs in a separate short-lived process.
When the pool still holds the lock after its previous client has exited or
disconnected, the client rechecks for up to one second. If the holder is live
or unidentified, the requester receives the usual busy refusal. Concurrent
attaches can still race between the check and libshpool taking the lock.
The attach attempt is the only
operation that actually takes the lock — it is a transaction, not an
observation — so its answer is authoritative, and §6 spends it: `ATTACH_EXIT_BUSY`
names the reason in the dashboard and corrects the row it came from. An attach of
*ours* that ends is the same evidence read the other way, and corrects the row the
same way (`presume_detached`): the lock it was holding is free until someone takes
it again, whatever the bit the host is still serving says.

**Still open: which pool engine.** The adjudication asked to price **tmux**
(`tmux -S`, private socket) and **zellij** behind the existing
`open_in_pool`/`attach` seam before committing further to shpool. Zellij's
isolation is probe-verified on 0.44.3: `ZELLIJ_SOCKET_DIR` gives a fully private
session/socket namespace (a background session there is invisible to the user's
own `zellij list-sessions`), `ZELLIJ_CONFIG_FILE`/`--data-dir` isolate
config/state, `attach --create-background` creates detached sessions, and
`dump-screen` provides capture. A multi-client engine would delete steal-attach,
the attached-bit overlay, and shpool's busy-exit-0 ambiguity outright. tmux still
edges zellij for the pool role: per-client size policy (`window-size latest` vs
zellij's smallest-client-wins grid, probe-verified) and protocol stability
(zellij namespaces its sockets by IPC `contract_version_N`, so a
contract-bumping upgrade strands running sessions).

Note that the three work items the ruling would retire are now *built*, which
changes the calculus: they are sunk cost rather than a reason to defer. What
remains true is the migration analysis — the blast radius is confined to
cm-server internals + cm-client, because the dashboard, wire protocol,
`LauncherState`, and the attach argv (`<exe> attach <name>`) are all
engine-blind. Concretely a switch would mean: rewrite `pty_pool.rs` (embedded
libshpool → driving the `zellij`/`tmux` CLI under an isolated env), rework
`open_in_pool`'s create step (`attach --background --cmd` → background create +
command layout; the login-shell/TERM wrapper carries over), swap cm-client's
list/attach internals, and adjust the daemon's idle-count and `stop` — with
per-session servers the daemon stops *hosting* sessions at all, so a daemon
restart stops killing them, which retires the upgrade edge in §3 as a side
effect. Days, not weeks; no state migration. **Running sessions can't move**
(same pty truth as ever) — the transition is kill + resume per session, or
letting both engines coexist on separate sockets while old sessions drain.

The hosts panel's `u` (§3, §9) changes what that side effect is worth without
changing whether it is worth having. `u` already turns an upgrade into a
reconnect: it verifies on the host before stopping anything, and resumes what
the stop ended. What it cannot do is make the restart free — a resumed session
is a new pid on the same transcript, so scrollback, in-flight work and anything
the agent held in memory are still lost, and the gate has to refuse a host that
is busy or that another client is attached to. A split pool (or per-session
servers) removes the restart from the picture entirely, and `u` would then be
deploy-and-reload with nothing to resume. Read the keystroke as evidence that
the edge is *survivable*, not as a reason the ruling matters less.

The cost of *staying* on shpool is a known, bounded list: the single-client
model and everything it forces (the busy-exit-0 wrapper, the attached-bit
overlay, steal-attach — all now built), no remote preview without attach, no
scrollback replay across reattach (`simple` restore), the resurrection guard,
and the shpool keybinding trie scanning input (we author the config, so its
detach binding can be disabled). What shpool buys for that: an embedded,
hermetic engine with no external binary or version matrix on any host,
in-process control with no CLI parsing, and the simplest possible mental model.
One zellij-specific spike item stays recorded: nested attach (a zellij attach
client inside a zellij pane — the phone-ssh persona) likely needs `ZELLIJ`
unset in the pane, mirroring tmux's `TMUX=` convention.

*Zellij library mode* — verified on crates.io — is a third rung:
`zellij-server` 0.44.3 is published as "the server-side library for Zellij"
(~129k lines) with `zellij-client` beside it, so embedding both halves the way
we embed libshpool is possible and would pin client and server to one contract
version by construction. But these are the binary's internals published to build
it, not a curated embedding API (no docs, no semver promises, churn every
release), and the tree is 47 crates including the `wasmi` WASM interpreter
(zellij's own UI chrome runs as wasm plugins) and `isahc` → libcurl (a C
dependency complicating the server crate's clean cross-compile). The realistic
ladder: shpool embedded (simplest, single-client) → zellij driven as an external
CLI (multi-client, host dependency + contract care) → zellij embedded (hermetic
multi-client, heaviest build).

### 10.3 End-to-end host verification

**The top remaining item.** The full remote lifecycle is implemented but has not
been exercised against a real Linux host from a real laptop — the dev sandbox
has no remote. Until it has, the feature ships off by default behind the
`remote` cargo feature. The checklist for that session:

- `loginctl enable-linger` on the host, then verify the daemon survives logout
  *and* that the socket-gone rebind fires if linger is absent (§2).
- The ControlMaster sharing on attach windows (§4 step 3) — confirm an attach
  opens with no auth prompt, and that a master death detaches every window on
  that host without disturbing the pooled sessions.
- Auto-reattach across a real laptop sleep (§7), and that a `D`-detached
  session stays detached through it.
- The canonical-path round trip against a host whose `$HOME` differs from the
  client's (§3), including a `w` work tab into a `~` cwd.
- A steal from a second client, and the attached-bit overlay's accuracy (§10.2).
- Pooled-localhost on the server itself, with a phone-ssh zellij session and a
  laptop dashboard attached to the same pool (§10.1).

### 10.4 Smaller deferred items

- **Per-host keep-awake and remote focus/bell.** The sleep inhibitor and the
  `miao focus` bell are both client-side and only meaningful for sessions with a
  local window; a remote session that wants attention currently reaches the
  user through the row, not the OS.
- ~~**A musl payload.**~~ — done. The two musl targets are built and published,
  the deploy loops `[gnu, musl]` and keeps the first the host proves it can run,
  and a released (gnu-only) dashboard downloads the published musl asset when it
  meets a host with no generic loader. glibc stays preferred because its NSS is
  load-bearing: a static build cannot see LDAP/SSSD users, and the session fails
  to attach rather than degrading — which is why the host-run check is now
  `self-check` (it resolves the user) instead of `--version` (which never did).
- **`remote_shell_argv` doesn't survive a fish login shell.** The `w` work-tab
  command emits `cd '<dir>' && exec "${SHELL:-/bin/sh}" -l`, and
  `${SHELL:-/bin/sh}` is not fish syntax — the same class of bug the deploy path
  hit and fixed with `login_shell_safe`. It can't reuse that wrapper directly:
  the cwd is already single-quoted by `shell_quote_host_path`, which collides
  with the wrapper's own quoting, so it needs its own thought (§3's `~` handling
  is the constraint).
- **A clippy `disallowed-methods` quarantine on `is_local()`**, to keep new
  code asking about capabilities rather than locality.
