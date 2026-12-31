# Changelog

All notable changes to captain-miao are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.19.1] - 2026-12-31

**This release still includes `miao-server`.** The v0.19.0 notes said the next release would support only Tower. That change has moved to a later release. Follow the [migration guide and discussion](https://github.com/hyperlogue/captain-miao/issues/13) to prepare.

### New

- **SSH reconnects** keep a host's sessions listed at their last known status and queue your commands until the host confirms each session is still there.
- **Session launcher** lists directories by name with the parent path alongside, in a single panel with the launch settings.
- **Antigravity on Tower** now needs Tower's hook plugin, which you install once on each host with `tower-cli hooks install antigravity`.

### Fixed

- **Directory search** lists the path you type only after confirming that it exists.
- **Model and effort** reset without showing an error when you switch host or harness.
- **Needs-input marks** on Tower sessions stay set instead of reverting, and hosts whose Tower is too old to store them report an error.
- **Tower session tabs** with clipboard sharing wait up to 30 seconds for the host to reconnect instead of failing and opening a duplicate.
- **Codex on local Tower** supports `/side` conversations in app-server mode and reconnects after app-server updates.
- **Claude Code on local Tower** no longer shows as working because of shell activity alone.
- **Antigravity on local Tower** keeps settings changes between sessions and stays on the main conversation when subagents start.
- **Nix packages** `captain-miao-with-servers` and `captain-miao-server-payloads` build again.

## [0.19.0] - 2026-12-12

**This is the last release to support `miao-server`. The next release will support only Tower.** Follow the [migration guide and discussion](https://github.com/hyperlogue/captain-miao/issues/13) before upgrading beyond v0.19.0.

### New

- **Session launcher** brings directory search, host, harness, model, effort and worktree settings into one popup under `O`.
- **Directory search** shows live suggestions, including hidden folders, with `Tab` to complete a path and `Ctrl-1` through `Ctrl-6` to pick a visible result.
- **Launch settings** open with `Ctrl-O` and support arrow keys, `hjkl` and direct shortcuts for each choice.
- **Model and effort** start from the focused session’s choices when a compatible Tower daemon offers them, with `Ctrl-Y` and `Ctrl-R` to cycle and `m` in settings to hide models.
- **SSH hosts** can opt into Tower individually for session management, resume history, host metrics and Git operations.
- **Git push reviews** list the outgoing commits and destination on supported Tower hosts.

### Fixed

- **Session resume** focuses or reattaches to a running Tower conversation instead of opening a duplicate.
- **Codex restarts** wait for Tower to release the previous session before reopening the conversation.
- **Session timestamps** stay intact when Tower reconnects, and rows with equal rankings keep a stable order.
- **Git sync status** checks the configured upstream on Tower hosts when you open the detail panel.

## [0.18.0] - 2026-11-20

Thanks to @bwets for reporting the Distrobox launch issue and suggesting a wrapper ([#11](https://github.com/hyperlogue/captain-miao/issues/11)).

### New

- **Session management** gains an experimental [Tower](https://github.com/hyperlogue/tower) backend for local and SSH sessions. In the next release, we plan to move all session management and monitoring to this backend.
- **Development containers** can use `launcher.local_wrapper` for direct-local launches, resumes, and restarts, with `local_wrapper_passthrough_env` forwarding selected dashboard variables such as `CONTAINER_ID`.
- **Localhost work tabs** can run a configured command when you press `w`, such as opening a shell inside a development container.
- **Directory picker** opens with the selected session’s directory, agent, and host preselected when you press `O`.
- **Session restart** works in any status for sessions with a saved conversation ID, individually with `Space e` or in bulk with `Space E`.

### Fixed

- **Git sync status** checks the configured upstream while the detail panel is open and shows a check mark only after a recent successful check.

## [0.17.1] - 2026-11-13

Thanks to @TomGrozev for fixing omp waiting states
([#9](https://github.com/hyperlogue/captain-miao/pull/9)).

### New

- **Session details** show the agent process ID.

### Fixed

- **Directory picker** selects the focused session's directory on the first
  open after the host's directory list arrives.
- **Codex profiles** remain launchable after Codex saves settings such as a
  model change.
- **Codex status** clears a stale disconnected state after rewinding a session.
- **omp waiting states** show tool approvals, plan reviews, and extension
  dialogs as waiting, including prompts from subagents.

## [0.17.0] - 2026-11-07

### New

- **Dashboard actions** run in the background so navigation stays responsive,
  with progress notifications for operations that take longer than 0.8 seconds.
- **Session details** show reported effort beside the model for Claude Code,
  Codex, Pi, and omp when available.
- **Quick launch** with `o` starts a session using the selected session's agent,
  host, and directory. Previously, `o` reused the host and directory but launched
  the default agent instead of the selected session's agent.
- **Notifications** dismiss oldest first with `x` or `Esc` after closing panels
  and clearing pending shortcuts or search.

### Fixed

- **SSH recovery** replaces stalled connections when reconnecting a host and
  promptly checks connections after macOS wake or network changes.

## [0.16.0] - 2026-10-31

Thanks to @neopot for improving macOS test reliability
([#7](https://github.com/hyperlogue/captain-miao/pull/7),
[#8](https://github.com/hyperlogue/captain-miao/pull/8)).

### New

- **Launch and resume pickers** offer direct agent and host selection with
  `Ctrl-o`, including an agent filter for resumable conversations.
- **Resume lists** show cached sessions immediately while refreshing in the
  background, preserving your search and selection.
- **Idle tasks** let you mark persistent servers and other background commands
  as Idle via Preferences or `Space t i`, so the dashboard does not show the
  session as active.
- **Confirmation dialogs** use consistent keyboard controls and clearer titles.
- **Git pull notifications** show how many commits were pulled.

### Fixed

- **Antigravity task tracking** now shows sessions as active while background
  commands or timers are still running after a turn ends.
- **Kill, Restart and Resume** confirm session cleanup and prevent duplicate
  agents from reopening the same conversation.
- **Project environments** load approved parent `.envrc` files, preserve
  clipboard access and avoid Codex startup failures from mismatched libraries.
- **Session search** matches displayed names, clears stale filters and exits
  when Backspace is pressed on an empty query.
- **Startup failures** keep the agent's error output visible in its terminal.
- **Antigravity compaction** shows manual compaction status and hides stale
  context usage until a fresh measurement arrives.

### Removed

- **Server and Review states**, along with automatic idle-task learning, are
  replaced by explicit Idle task preferences.

## [0.15.0] - 2026-10-18

Thanks to @neopot for fixing Git push tracking
([#6](https://github.com/hyperlogue/captain-miao/pull/6)).

### New

- **Git push previews** show the destination and a scrollable list of outgoing
  commits with timestamps, authors and subjects before asking for confirmation.
- **Successful notifications** use green borders and labels.

### Fixed

- **Codex Kill and Restart** improve recovery after disconnected requests and
  verify background terminal cleanup with Codex 0.153.4+ and an updated host
  backend and session launcher.
- **Antigravity sessions** use the real home directory while preserving isolated
  settings and shared history.
- **Git push tracking** avoids false refresh errors when Git has already updated
  the remote-tracking branch.

## [0.14.0] - 2026-10-15

### New

- **Harness logos in Kitty** identify agents in the wide session table, with
  an **Agent logos** toggle under **Display** preferences or `ui.table.agent_logos`
  in the config file.
- **Antigravity prompts and titles** update as you work, with generated titles
  and renames reflected in the dashboard and resume picker.

### Fixed

- **Antigravity integration** improves idle, cancellation, approval and context
  tracking with `agy` 1.3.5, preserves conversation state and custom status lines,
  resets managed configuration when global settings are deleted, and avoids
  rescanning conversation history at startup and resume.
- **The new-session picker** cycles through every enabled harness with `Ctrl-T`
  in preference order, including agents absent from the dashboard's local `PATH`.

## [0.13.0] - 2026-10-13

### New

- **Codex app-server sessions** load approved direnv environments for Bash and
  zsh commands while respecting Codex environment policies, with already-loaded
  threads keeping their original environment until unloaded and resumed.
- **The port forwarding list** supports `Ctrl-N` and `Ctrl-P` for navigation.
- **New sessions** immediately appear as selected `Starting` rows while launching
  in the background, with `Enter` opening the session once ready unless further
  input cancels the request.
- **Successful session termination** no longer shows a notification.

### Fixed

- **Pi's resume picker** shows session names and first prompts, and honors
  custom locations set through `PI_CODING_AGENT_DIR` or
  `PI_CODING_AGENT_SESSION_DIR`.
- **Pi session details** refresh model and context information after model
  changes or conversation-tree navigation, and clear stale draft metadata when
  switching sessions.
- **Pi and omp hooks** preserve event order and time out failed deliveries so
  an unresponsive hook cannot stall the agent indefinitely.

### Removed

- **The `captain-miao-remote` Nix package** has been removed because the default
  `captain-miao` package already includes remote support, and
  `captain-miao-with-servers` now wraps it directly.

## [0.12.0] - 2026-10-06

Thanks to @TomGrozev for improving omp status tracking and the resume picker
([#5](https://github.com/hyperlogue/captain-miao/pull/5)).

### Added

- **A What's new popup** announces changes and upgrade warnings in new releases.
- **Message history** (`Space m`) shows severity, precise local timestamps
  and message ages, and supports dragging across text to copy it when the
  terminal permits clipboard writes.
- **Background-task tiers for omp** show `Task` for running async jobs,
  `Server` for recognised long-running services, and `Review` for an
  `r3 watch` after a turn ends.

### Changed

- **The notification window** has been redesigned.
- **Title-bar kittens in Kitty** have improved graphics.
- **Session shortcuts** now use `X` to close a session and `x` to dismiss the
  newest notification.
- **The `kill` command** has been renamed to `close_session`, with `kill`
  kept as a configuration alias for backward compatibility.
- **Pins and follow-up flags** are shared across dashboards and saved on the
  session's host, with existing local flags migrated automatically.
- **Pooled-session completion tracking** continues while dashboards are
  disconnected; upgrade `miao-server` on every pooled host, including
  localhost, to the matching version so finished turns mark the yellow
  needs-input dot.
- **Git push and pull** start immediately without confirmation, continue as
  you navigate, and retain the existing single-branch push and fast-forward
  pull safeguards.
- **Session launches and work tabs** show notifications only when an error
  occurs.

### Fixed

- **omp questions** display `Decision` and ring for attention.
- **omp sessions** appear in the resume picker with their title and first
  prompt, using the default session directory or `$PI_CODING_AGENT_DIR`.
- **Keyboard handling** consumes unknown leader sequences without triggering
  session actions, requires an explicit `y` for `[y/N]` prompts, and makes
  the complete shortcut list scrollable in help.
- **Escape** dismisses the newest notification after open dialogs, pending
  input and search filters have been cleared.
- **The Detail panel** hides session errors after five minutes.
- **Daemon recovery** preserves live sessions when sockets are unavailable
  and uses consistent socket paths across local and SSH connections, with
  compatibility links for a verified older daemon until its planned restart.
- **Force-attaching pooled sessions** succeeds even when the previous
  client's input is blocked by a full terminal buffer, while large pastes
  retain their complete contents.
- **Release retries** reuse published GitHub assets and resume missing npm
  packages even after build artifacts have expired.

## [0.11.0] - 2026-10-03

### Added

- **SSH agent forwarding for Git push and pull** follows your SSH configuration
  (for example, `ForwardAgent yes` for a trusted host), with no separate host
  toggle, giving remote Git commands access to your local agent only during
  network operations; update `miao-server` to use it.
- **Work tab commands** receive `$MIAO_WORKDIR` (the project directory, such as
  `/work/payments-api`) and `$MIAO_WORKSPACE` (a stable name that includes the
  project directory name, such as `miao-payments-api-8c583c4f053ebee9`),
  letting you reopen the same terminal multiplexer workspace.

  Set the host's **Work tab command** to either example, then press `w` on a
  session:

  [Zellij](https://zellij.dev/documentation/commands):

  ```sh
  zellij attach --create "$MIAO_WORKSPACE" options --default-cwd "$MIAO_WORKDIR"
  ```

  [tmux](https://man.openbsd.org/tmux.1):

  ```sh
  tmux new-session -A -s "$MIAO_WORKSPACE" -c "$MIAO_WORKDIR"
  ```

### Changed

- **The Hosts panel** has been redesigned.
- **Work tabs** running a configured command close when it finishes successfully
  (for example, after detaching from Zellij or tmux), and stay open on errors
  so you can read the message and retry.

### Fixed

- **Work tabs** (`w`) honor SSH agent forwarding settings on independent
  connections; forwarding stays disabled on the shared server connection.
- **Remote connections** no longer reconnect endlessly when reusing an existing
  SSH connection.
- **Connection attempts** stop when hosts are removed and retry automatically
  after a timeout if the server never answers.
- **Session updates** no longer wait for slow port forwards or clipboard setup.
- **Timed-out remote commands** are discarded if unsent, preventing delayed
  actions such as killing sessions.
- **SSH forwarding controls** honor custom SSH ports, such as port `2222`, and
  connection-socket paths.
- **Server recovery** waits for healthy servers to restore missing sockets,
  avoiding unnecessary restarts and session loss.
- **Concurrent server downloads** no longer overwrite or delete each other's
  unfinished files during provisioning.

### Security

- **Clipboard sharing** stops new reads and active transfers when you turn it
  off or disable or remove the host—for example, turning it off during a
  screenshot paste cuts off the remaining transfer even if SSH cleanup is stuck.

  If two host rows share the same SSH connection and clipboard endpoint, disable
  sharing on both to fully revoke access.

- **SSH socket directories** are private and checked before use—for example,
  on a shared computer, the dashboard refuses a socket directory owned by another
  account or a symlink pointing to a different location.

## [0.10.0] - 2026-10-02

### Added

- **Git status in Detail** shows the current branch, upstream, ahead/behind counts,
  working-tree changes and conflicts, with `Space v p` to push and `Space v l`
  to pull (fast-forward only).
- **Remote work tabs (`w`)** can run a command of your choice, then return to
  the default login shell.

### Changed

- **The Hosts panel** keeps CPU, memory, disk and latency in a compact list;
  press `Enter` for details and use Connection, Codex and Services tabs to edit.
- **Toggle shortcuts** now use `Space t`: `v` for preview, `d` for Detail,
  `z` for keep-awake and `s` for the session record, with custom bindings
  supporting up to three chords.

### Fixed

- **The Codex app-server resume picker** now lists editor conversations
  alongside interactive CLI sessions.
- **Codex's `/resume` picker** works in app-server mode without disrupting
  the current session.
- **Codex cleanup** handles conversations before their first message;
  restart existing launchers to get the fix.
- **Grok approval status** stays accurate when summaries update.
- **Interrupted or exited launchers** no longer leave stale dashboard session
  rows.

## [0.9.3] - 2026-09-18

This release only contains release pipeline change. The 0.9.2 version isn't fully
published on npm, so this version is also used to get a fully-published latest
version.

### Fixed

- **npm releases tolerate registry delays and resume failed publication jobs**,
  with a ten-minute visibility wait and existing GitHub release assets preserved.

## [0.9.2] - 2026-09-17

Thanks to @g1ibby for fixing agent launches with non-JSON hook settings
([#4](https://github.com/hyperlogue/captain-miao/pull/4)).

### Added

- **Recovery keys appear in the Detail panel when a session has problems**:
  `x` to remove, `Space e` to restart, `Space h` to inspect the host, and `y`
  to copy the session ID.

### Changed

- **Kitty work tabs stay together beside the dashboard and session tabs**,
  and opening the same working directory again focuses its existing work tab.
- **Use `x` to force-remove stale Codex app-server sessions** when the server
  is unreachable or the conversation is missing, with a clear removal result
  and a warning if server-side work may still be running.

### Fixed

- **Kimi, OpenCode, Pi and omp sessions launch correctly** with hook settings
  in their native formats.
- **OpenCode preserves project settings and explicit custom-config overrides**,
  without loading global plugins twice.
- **OpenCode child-session completion no longer falsely marks the parent idle**
  because of reordered hook events.
- **Failed or cancelled Pi compaction clears `Compacting`**, reports terminal
  failures and keeps automatic retries active.
- **Codex app-server tracking survives `/btw` side questions**, keeping the
  main conversation's status and identity accurate.
- **The resume picker immediately rejects a Codex conversation already managed
  on the selected host**, preventing a duplicate session. App-server mode would
  reject it anyway, but only after a long timeout.

### Removed

- **The host-utilization legend no longer takes up panel space**, with the
  utilization values and warning colors retained.

## [0.9.1] - 2026-09-12

### Added

- **The Hosts panel shows disk usage alongside CPU and memory**, measuring the
  host's home filesystem and highlighting all three percentages at 80% and 90%
  (yellow and red by default).

### Fixed

- **Fixed high-impact bugs in the Codex app-server integration:**
  - Disconnected sessions can be restarted after a daemon restart, preserving
    their saved conversations.
  - Kill removes stale sessions when the server is unreachable or the thread is
    missing; lost internal-helper creation replies no longer block main-thread
    cleanup.
  - Sessions remain removable during startup and after launcher-control sockets
    disappear, so failed launches and lost sockets do not strand rows.
  - Sessions no longer stay stuck in compaction after generation resumes.
- **Host connections stay responsive during session-history and system-metric
  requests**, and sending commands while a reply is arriving no longer causes
  false disconnects.

## [0.9.0] - 2026-09-11

### Added

- **Codex app-server support** provides faster status updates and can be enabled
  per host, including localhost ([extra setup](docs/codex-app-server.md) is
  required, so native mode remains the default).
- **An SSH port-forwarding manager** (`Space h`, then `f`) lets you add, edit,
  duplicate, toggle, and bulk-import local, remote, and SOCKS forwards, with
  live status and changes that apply without reconnecting the host.
- **`Ctrl+V` attaches images in remote Codex sessions** when the host's Clipboard
  option is enabled.
- **The first host in the Hosts panel is now the launch default**, with `J` / `K`
  to reorder hosts and existing defaults preserved during migration.

### Fixed

- **Codex integration fixes:**
  - **Codex titles and session IDs refresh on resume and restart**, so idle
    sessions leave `Starting` without a prompt and renamed sessions appear
    correctly in the dashboard and resume picker.
  - **Codex catch-up summaries no longer replace session names or last prompts**
    or report false disconnects in app-server mode.
  - **Pooled sessions restore their current keyboard, mouse, and paste modes on
    reattach**, including Codex input.
- **Closing a session window reliably closes or detaches the session** according
  to your settings.
- **Closing or restarting app-server sessions no longer freezes the dashboard**,
  and failures leave the session visible so you can retry.

## [0.8.1] - 2026-09-04

### Fixed

- **A Claude session's row no longer drifts and stays drifted**, in three cases
  where nothing woke it.
  - A prompt queued mid-turn no longer runs showing `Idle`, which a tool-less
    turn showed throughout.
  - A session whose subagents outlive its turn stays `Active` instead of parking
    at `Idle` for minutes.
  - The directory follows the transcript, not the `CwdChanged` hook, which fired
    for the Bash tool and could strand a row on a subdirectory for hours.
- **A typo in `config.toml` no longer discards the rest of the file** — only
  `[terminal] backend` validated its value and nothing read it, so
  `backend = "kity"` reset colors, keybinds and `rc_password` too (the key is
  gone and now ignored).

## [0.8.0] - 2026-09-03

Thanks to @TomGrozev, who added an `inherit_env` config
([#3](https://github.com/hyperlogue/captain-miao/pull/3)).

### Added

- **`[remote] inherit_env` forwards named host environment variables into remote
  sessions**, so a secret like `ANTHROPIC_API_KEY` reaches the agent instead of
  being pasted in by hand. This is opt-in, and by default no environment variables
  are sent, except for the default ones sent by libshpool.
- **The Model column follows a Claude Code `/model` immediately** instead of
  waiting for the new model to answer, including a switch made on an idle
  session, which never showed up at all before.

### Changed

- **The workdir picker opens on the focused session's directory and holds that
  choice as you cycle hosts with `Ctrl-h`**, so launching a second session
  alongside the one you are looking at is a single Enter.
- **A dropped remote link reconnects without re-interrogating the host**,
  reusing a clean probe for up to 60s and ramping the forwarded-socket retries
  from 25ms rather than a flat 400ms.

### Fixed

- **A managed Codex session no longer asks you to trust its hooks on every
  launch**, and refreshing its profile now keeps Codex's own directory-trust
  answers and `/model` change instead of discarding them.
- **Clearing a pin or a bell on a pooled row sticks**, where the host used to
  put it straight back at the next reload and leave a quiet session parked in
  the attention tier for good.
- **Editing a host's connection options takes effect** — `Port`, `User`,
  `IdentityFile`, `ProxyJump` and the timeouts were all inert, because the
  fresh dial rejoined the ssh master minted under the old ones.
- **A host that stops answering mid-connect no longer parks in `Connecting`**
  until you restart the dashboard.
- **Esc closes the workdir picker with a path typed in**, rather than emptying
  the field and making you press it a second time.

## [0.7.0] - 2026-08-23

### Added

- **A preferences panel (`,` / `Space p`)** sets which agents the pickers offer
  and in what order, the session layout, keep-awake, on-window-close, the
  context-pressure thresholds, preview refresh, the table's colors, and Kitty's
  remote-control password.
- **Grok Build `Ctrl+V` pastes a screenshot in a remote session**, the same
  clipboard offer the other shimmable agents use.

### Changed

- **Grok Build tracking now runs through 1.0.5**, so titles, branch, token
  counts, choice prompts and background work all reach the dashboard.
- **Grok sessions run in your real `~/.grok`** instead of a synthetic
  `GROK_HOME` (delete the leftover `~/.local/state/captain-miao/grok-home`
  once old sessions have exited).
- **Managed Codex sessions use an owned profile in the real Codex home**
  instead of a synthetic `CODEX_HOME` (leftover
  `~/.local/state/captain-miao/codex-home` is ignored; remove it yourself after
  old sessions exit).
- **A typed workdir sits on the recents list as a ranked row**, so Enter takes
  it when it beats a filter hit.

### Fixed

- **Pooled rows attach from a direct-local dashboard**, so sessions a remote
  client launched into this machine's daemon are no longer dead-ended on
  Enter/`D`/steal and no longer all look free.
- **Reattaching to a pooled Grok session restores the screen it was using** —
  the alt screen, mouse tracking, bracketed paste and (under kitty/foot) the
  keyboard-protocol push, none of which a plain restore replayed.
- **A daemon restart no longer leaves pooled sessions running but
  unattachable**; leftover launchers now exit when the daemon that minted their
  name is gone, and a fresh daemon reaps any it still sees.
- **`miao-server daemon stop` waits until the pool is actually gone** instead
  of returning on the signal, which is what left an upgrade showing two rows
  per session with the second frozen.
- **A host upgrade no longer restores sessions it failed to end**, which used
  to fork a transcript between two live agents.
- **A Grok choice prompt reads as a Decision** and rings for attention, rather
  than looking like a session doing work.
- **A Grok session with live background work no longer reads Idle** — an
  `r3 watch` lands on Review, a parked server or `/loop` on Server, and a
  finite task on Task.
- **A Grok subagent's auto-allowed tool no longer strands the parent row on
  Approval** for minutes with no prompt on screen, while a subagent that
  genuinely is waiting still shows one.
- **A Grok background subagent no longer wears the parent's title.**
- **A Grok `/compact` drops the row's token count to what the session now
  holds**, rather than leaving it on the last completed turn's total until the
  next turn ends.
- **Grok token counts follow a `signals.json` replace**, the same file-watch
  re-arm as `/rename` on `summary.json`.
- **Grok's glance column drops the `<user_query>` harness wrapper** so the row
  shows the typed prompt.
- **A Grok `/rename` reaches the dashboard row.**
- **A bare name in the workdir picker is always a filter**, never a launch of
  Linux `/sys` or any coincidental directory next to the dashboard.
- **Codex trust survives a managed launch** instead of prompting again every
  time.
- **A wide emoji next to an overlay no longer punches a hole in its border.**
- **Kitty's `miao:sessions` tab is created to the right of the dashboard tab**
  rather than at the end of the tab bar.
- **The npm launcher runs on a bun-only machine**; `miao` no longer fails after
  `bun add -g` when no `node` binary is on PATH.

## [0.6.0] - 2026-08-19

🙏 Thanks to [@TomGrozev](https://github.com/TomGrozev), who contributed the omp
backend in #2, and to [@juniperrrrr](https://github.com/juniperrrrr) for the agy
request in #1.

### Added

- **[omp](https://github.com/can1357/oh-my-pi) joins the agent backends.**

### Changed

- **Restart (`Space e` / `Space E`) and host upgrades now accept a row parked on
  a background server or an r3 review-watch**, so one such row no longer makes a
  whole host un-upgradeable.
- **The new-session popup rules its settings line off from the path you type
  into**, and that line no longer paints as though it were a selected row.

### Fixed

- **Codex reads its state from the home its sessions actually write to**, so a
  `/rename` reaches the row and the resume picker is no longer permanently empty.
- **A Codex session driving its own goal stays `Active` between turns** instead
  of reading `Idle` while it works flat out.
- **A Reasonix session waiting on an `ask` question reads as a decision** and
  rings for attention, rather than looking like one doing work.
- **`Ctrl-d` in the workdir picker forgets a recent dir on the host that owns
  it** — on a remote host or under pooled-localhost it previously did nothing.

## [0.5.0] - 2026-08-18

### Added

- **Five more agent backends** — `kimi`, `grok`, `opencode`, `pi` and Google's
  Antigravity — each tracking status and launching, resuming and (where the
  agent can) forking, with its own known limits listed in the README.
- **An iTerm2 terminal backend** (macOS, iTerm2 ≥ 3.0): hand launches bind to
  their window, `Enter` focuses, `D` closes and `miao focus` works, and previews
  come back as plain text since iTerm2 reports no colour.
- **The resume picker (`r`) works on Reasonix, Kimi, Grok and opencode.**
- **Token and model columns for Kimi, opencode, Pi and Antigravity**, taken
  straight off the hook payload where the agent knows the numbers.
- **`Space m` opens a log of the footer's status messages** (last 200, in
  memory), so a message that scrolled past is still readable.
- **The detail panel names a session's worktree** when it has one.

### Changed

- **Agents launch through one subcommand, `miao launch <agent> [dir]`** — the
  per-agent spellings (`miao claude`, `miao codex`, …) are gone rather than
  aliased.
- **An agent that logs in for the first time inside a captain-miao session keeps
  its credentials**, which move into your real agent home on the next launch
  instead of staying invisible in the synthetic one.
- **The columns ahead of Status are four cells tighter**: the follow-up bell is
  now a one-cell dot, the override indicator folds into the status cell, and the
  icon column is fixed-width, so nothing shifts when a host connects or a wider
  mark scrolls into view.
- **A session running in another terminal instance no longer gets a glyph in the
  icon column** — the row still dims, and the preview and detail panel both name
  the instance it lives in.
- **A hand-typed `miao launch <agent>` in a bare Ghostty window is refused**,
  naming `o` / `O` instead, since Ghostty exports no per-surface id to bind such
  a session to its window.
- **The agent cycle key offers only backends that are installed**, instead of
  cycling through seven and failing at launch.
- **`f` hides itself on a backend whose resume cannot branch**, and says why on a
  session with no known id, rather than offering a key that does nothing.
- **The hosts row editor draws as a card over the list**, wraps long values
  instead of truncating them, and carries the clipboard offer as a field rather
  than a separate key.
- **The dashboard no longer implies a signal its backend cannot send** — `s`
  names the backend that has no approval prompt to report, and a context column
  with no number reads `n/a` rather than blank.

### Fixed

- **Ending or restarting a session closes its window after the process in it
  exits**, instead of tearing the window down around a live process — which on
  Ghostty raised a confirmation dialog on the doomed tab.
- **A Claude session started from the dashboard no longer inherits the launching
  session's environment**, whose `CLAUDE_CODE_CHILD_SESSION` marker turned off
  the transcript captain-miao folds for status, title and context tokens.
- **Ghostty could not launch a session at all**, from two faults found driving a
  real Ghostty 1.3.1: the command carried a `shell:` prefix only the config file
  accepts, and `new tab` was asked for without naming a window.
- **`miao focus` works on Ghostty**, where the dashboard could not tell which
  surface it was in and so printed `No dashboard running` while one was.
- **The header paw and its cat no longer draw on iTerm2**, where inherited
  `KITTY_*` variables had the dashboard believe kitty was painting its cells.
- **opencode sessions no longer read as "working" forever** — the generated
  plugin registered six handler keys opencode never looks for, and fixing that
  also turned on the session id, title, tool name, and token and model columns.
- **Kimi hooks never fired at all**, because the `matcher = "*"` every other
  backend spells "every tool" fails to compile as the JS regex Kimi expects.
- **An opencode approval prompt now reaches the dashboard**, which had subscribed
  an event that exists only in opencode's drifted SDK types.
- **An opencode subagent no longer wears the parent's row**, whose status,
  tokens, model and resume id it used to overwrite mid-turn.
- **Pressing Esc in opencode no longer parks an error on the row** — the abort it
  publishes beside the idle events is the turn ending, not failing.
- **A first-ever Kimi session's transcripts and login land in the real
  `~/.kimi-code`**, not inside the synthetic home where the dashboard never saw
  them.
- **A plugin or hook deleted from the real config dir no longer leaves a dangling
  symlink** in the opencode and Grok mirrors for the agent's loader to trip on.
- **`direnv`'s allow-status is checked on every backend**, not only Claude, where
  a blocked `.envrc` elsewhere produced no agent and no visible reason.
- **The resume picker no longer answers `opencode not found in PATH`** in place
  of "No resumable sessions" on a machine that never installed it.
- **Closing a remote session's window takes its row with it**, instead of leaving
  it up for a second reading as attached in another terminal and offering to
  steal a session nobody holds.
- **`D`, and a closed window under `on_window_close = "detach"`, no longer offer
  to steal the session they just put down.**
- **Editing one row in the hosts panel reconnects only that host**, instead of
  re-dialling every box and losing every remote row for the multi-second storm.
- **A host still fetching its sessions keeps its loading line**, instead of
  briefly presenting a host that had told us nothing as a host with nothing on
  it.
- **A host that settled on a musl server is offered musl again** after the
  dashboard's version moves, and a refused deploy retries rather than leaving the
  host on its old server.
- **A background shell that outlives a compaction shows through `Compacted`**,
  instead of parking the row there for as long as the shell runs.

## [0.4.0] - 2026-08-14

### Added

- **Ghostty is a third terminal backend** (macOS only, Ghostty ≥ 1.3), driven
  through its AppleScript dictionary — which reads no window screen, so there is
  no preview, and cannot reparent a surface, so `t` and `Space l` hide
  themselves.
- **Reasonix is a third agent backend**, launched with `miao reasonix [dir]`:
  rows track status and launch, resume and fork work, but there are no token or
  model columns, no resume-picker entries, no worktrees and no background-task
  tiers.
- **`p` in the hosts panel offers that host this machine's clipboard**, so
  `Ctrl+V` in an agent running there attaches a screenshot you just took here —
  images only, never text, off by default and per host (Codex reads the
  clipboard in-process, so it instead gets a `clipboard-paste` command that
  writes the image into the session and prints the path to hand it).
- **`miao-bundled-all-server-v<version>-<target>.tar.gz`** — a larger download
  carrying every published server (both arches, glibc and musl), for a mixed
  fleet or a machine that can't reach the network at deploy time.
- **Nix: the servers a dashboard can deploy are now an override** —
  `captain-miao-with-servers` carries a static musl x86-64 server that runs on
  any x86-64 Linux host regardless of its libc, and
  `.override { targets = [ … ]; }` widens that fleet without rebuilding the
  dashboard.

### Changed

- **Every prebuilt binary now carries an x86-64 glibc `miao-server`**, so setting
  up a remote host that has nothing installed no longer waits on a download
  (other architectures, and hosts with no glibc, still fetch theirs at deploy
  time).
- **Release tarballs are named `miao-v<version>-<target>.tar.gz`**, matching the
  binary rather than the project; npm installs are unaffected.
- **The bundled `miao-server` is 44% smaller** — about 1.24 MiB off every
  download — since it builds size-tuned without the SQLite features it never
  uses, keeping the pty path at full optimization, and its payload is compressed
  with xz rather than gzip.
- **The hosts panel never shows a stale CPU, memory or latency figure** — a
  spinner stands in until a reading arrives and `cpu/mem unavailable` where a
  probe came back empty-handed — so the three numbers on a row are always
  current, and the latency one is now labelled.
- **The hosts panel's row editor behaves like a form**: `S-Tab`, the arrows and
  `Ctrl-n`/`Ctrl-p` walk the fields both ways, each field takes the usual
  readline keys, `Esc` abandons an edit instead of committing it, and `Ctrl-e` /
  `Ctrl-t` open it straight on the icon or the target.
- **A refused attach now names its refusal** — a pty another client holds, or a
  session that is already gone — and corrects the row it came from, rather than
  sharing one catch-all failure message.
- **Pooled sessions no longer swallow `Ctrl-Space Ctrl-q`**, libshpool's own
  detach chord, which duplicated `D` and squatted a prefix an agent TUI may want.

### Fixed

- **The dashboard header no longer smears** when the ☁️ tally or the default
  host's icon changes width, which could leave a stray digit, a swallowed one,
  and no host icon at all.
- **A session waiting on an [r3](https://github.com/hyperlogue/r3) review is
  flagged again** when its `r3 watch` was `exec`'d and left no wrapper shell
  behind, instead of sitting busy on `Task` while a person waited.
- **A detached row held by another client now clears when that client leaves**,
  so it no longer sits marked 👀 indefinitely with `Space A` skipping it and
  `Enter` offering to kick nobody.
- **A host running an agent backend this dashboard predates no longer costs you
  every row on it**: an unrecognized name used to fail the whole snapshot frame,
  and now decodes to an inert unknown backend.

### Removed

- **Nix: the `captain-miao-bundle-*` packages** — use `captain-miao-with-servers`
  instead, which doesn't relink the dashboard every time the server fleet
  changes.
- **Nix: `captain-miao-servers` is renamed `captain-miao-server-payloads`**, one
  letter from `captain-miao-server` and meaning the opposite — most people want
  `captain-miao-with-servers` and never name either.

## [0.3.0] - 2026-08-12

### Added

- **Remote dev is out of the experimental stage.** Federate several machines into
  one dashboard: each host runs its sessions in its own pty pool, so a dropped
  connection or a slept laptop detaches windows without touching the sessions,
  and reconnecting brings them back.
  - `Space h` opens a hosts panel showing each host's connection state, session
    counts, daemon version, latency, and CPU + memory, with `l` for its full
    connection log and `c` to suspend a host in place instead of deleting it.
  - The dashboard deploys `miao-server` to a host that hasn't got one, offering a
    build and letting the host prove it can run it; `cargo xtask dist` is what
    bundles the servers into a dashboard.
  - A host with no terminfo entry for your `TERM` is offered this terminal's,
    which stops sessions there silently falling back to `xterm-256color`.
  - `u` upgrades a host's server in place, and the panel says which hosts a
    restart would move.
  - Each host takes verbatim ssh `Options`, mostly for port forwards — they come
    up with the connection, come back after a reconnect, and go away with it.
  - `Space A` attaches a window to every detached session that is free to take.
  - `[launcher] pooled = true` runs _this_ machine's sessions in a pool too, so
    they survive closing the window, a crashed multiplexer, and logging out.
  - `programs.captain-miao.server.enable = true` — a Home Manager module, and the
    whole setup a Nix host needs to be reachable from another machine's dashboard.

- 🧪 Add experimental support for **tmux**, as a third terminal backend alongside
  Kitty and zellij. Probe-verified against tmux 3.7b only; the documented ≥ 3.2
  floor is a claim, not a tested one.

- 🧪 Add experimental support for **git worktrees**: `Ctrl-g` in the new-session
  picker starts the session in a fresh one, which the agent creates and owns.

- **Misc**
  - `Space l` switches between one shared session tab and one tab per session.
  - The dashboard's own tab says how many sessions want you — `miao (2)`.

### Changed

- **The commands are now `miao`, `miao-server` and `miao-client`** (were
  `captain-miao`, …) — re-run your installer, and delete the old `captain-miao`
  binary if `cargo install` left one in `~/.cargo/bin`.
- **The shared tab holding your sessions is `miao:sessions`**, renamed from
  `cm:sessions`; sessions in an old tab keep running and stay reachable.
- **`r` lists one host at a time** (named in the picker, `Ctrl-h` switches), so
  the cross-host browser `b` is gone.
- **The resume picker loads off the UI thread** and shows the 50 most recent
  sessions on the default host, keeping your typed filter when the list lands.
- **Killing a remote session answers the keystroke** instead of freezing the
  dashboard for the ssh round trip.
- **Pooled sessions are created by their first attach**, so the agent's TUI probes
  a real terminal and Shift+Enter no longer arrives as a bare Enter.
- **Attach windows report their own end** rather than being found by polling the
  whole window tree, which on zellij cost about 20 ms per pane.
- **A host that is still dialing says so** instead of counting with the ones that
  are down.
- **The status glyphs are ordinary emoji**, so they no longer need a Nerd Font.
- **Keep-awake counts only sessions on this machine**, so a busy session on a
  remote host no longer keeps your laptop awake.
- **Release binaries are about 20% smaller** (LTO, and 11 crates dropped from the
  dependency tree) — `--help` is no longer coloured and third-party crates no
  longer log at ERROR.

### Fixed

- **The cursor stays on the session you selected** when something re-sorts the
  table underneath it.
- **A long-running session no longer freezes on macOS** when the periodic
  `$TMPDIR` sweep deletes its hook socket out from under it.
- **`w` works on a remote host whose login shell is fish.**
- **A failed window-tree snapshot no longer drops every window binding.**

### Removed

- **The mute flag (`m`).** A session you don't want to look at is one you scroll
  past; a `muted` left in your state files is ignored.

## [0.2.1] - 2026-08-02

### Added

- **Startup check for the terminal control channel.** Being _in_ a supported
  terminal is not the same as being able to drive it. On Kitty, a remote-control
  setup that is missing `listen_on` or carries a mismatched password used to
  surface one failed action at a time, with kitty's raw error in the status line;
  captain-miao now proves the channel works before the dashboard takes over the
  screen, and a failure prints which half of the setup is wrong — plus the config
  block to fix it — while stderr is still visible.

### Fixed

- **Codex sessions on macOS track their transcript again.** Codex rows showed no
  context usage, never picked up the first-prompt title, and stayed green forever
  after an Esc-interrupt: the rollout watch matched the wrong spelling of a
  symlinked path, and macOS reports nothing at all for the way Codex writes (one
  long-held file descriptor, appended to for the whole session). Context tokens
  and interrupts now land with the event that caused them, and the watch parks
  itself while a session is idle, so a session sitting at rest costs nothing.
- **Codex no longer refuses to start with "local database appears to be
  damaged."** The synthetic `$CODEX_HOME` now repairs entries where a real file
  sits where a link into your real `~/.codex` belongs — what Codex leaves behind
  whenever it adds a new state file, which eventually split a SQLite database
  across the two homes.
- **Review-pending detection for commands containing a quote.** An `r3 watch`
  wrapped in something like `nix develop … --command bash -c '…'` was truncated
  when normalised, so the row sat at "Task" instead of "Review" — and every
  command wrapped that way collapsed onto a single entry in the learned
  long-running set.
- **`CLAUDE_CONFIG_DIR` is honoured** when locating Claude's home. An instance
  that relocates the agent's config dir no longer has the resume picker and the
  `b` browser listing every project from the real `~/.claude` instead.
- **`nix build` works again.** The build's source filter dropped `assets/`, so
  the logo the dashboard embeds at compile time was missing and the build failed.

### Changed

- **README rewritten around installation and configuration**, gathering the
  Cargo, npm, and Nix routes under one section and documenting every CLI
  subcommand and config key in tables.

### Security

- **The recommended Kitty setup is now scoped by an authorization script.**
  Pairing the remote-control password with a small `is_cmd_allowed` script shuts
  the in-terminal escape-code channel outright — the vector by which a shell
  running inside a Kitty window, including one on the far end of an ssh session,
  could otherwise drive your terminal — and confines even an authenticated
  request to the eight commands captain-miao actually issues. The README carries
  the script, and now says plainly that substituting your own password is what
  makes that check real: the built-in default is a published constant and
  authenticates nothing on its own.

## [0.2.0] - 2026-08-01

First public release.

(0.1.0 was never a usable release: its four per-platform binary packages reached
npm, but the launcher that resolves them did not, and no GitHub Release was ever
cut. 0.2.0 is the first version published as a complete set.)

### Added

- **The whole fleet at a glance.** Every agent session in one table — status,
  working directory, model, context usage, git branch, and a live transcript
  preview — so you can tell at a glance which session is working, which is
  waiting on you, and which has finished.
- **Claude Code and Codex.** Both agents are supported side by side, and rows of
  either kind mix freely in one dashboard.
- **Full session lifecycle from the dashboard.** Launch, resume, fork, and kill
  sessions without leaving it, with a filterable picker over recent working
  directories and path completion for new ones.
- **Status detection that distinguishes waiting from working.** Sessions blocked
  on your approval or an answer are flagged and sorted to the top; `s` jumps to
  the next one needing attention.
- **Background jobs split into Task and Server.** A build or test the agent is
  waiting on keeps the session green, grouped with the active sessions, and your
  machine awake. A dev server or watcher the agent parked does not — it goes
  yellow, sorts with the idle sessions, and flags itself for follow-up. Common
  dev servers are recognised out of the box, and anything unrecognised that runs
  past an hour is learned, so it is classified correctly from the first moment
  next time.
- **Review-pending detection for [r3](https://github.com/hyperlogue/r3).** When
  every background job a session is waiting on is an `r3 watch`, the agent is
  blocked on a human review rather than working, and the row says so.
- **Kitty and zellij backends.** captain-miao brings no terminal of its own — it
  drives the one you already run, so every session is a native window or pane.
- **Switchable session layout.** Stacked (all sessions in one shared
  `cm:sessions` tab, the dashboard being the switcher) or per-tab (one tab each,
  switchable with your terminal's own keys). `Space l` toggles it, and the choice
  persists.
- **Keep-awake.** Prevents the machine from sleeping while any session is still
  working (`caffeinate` on macOS, `systemd-inhibit` on Linux), with an indicator
  shown only while it is actively inhibiting.
- **Pin, mute, and follow-up flags**, plus per-directory icon and colour marks
  with a searchable emoji picker.
- **Configurable keybindings.** Every Normal-mode command is remappable from a
  `[keybinds]` table in `config.toml`, including the `Space`-leader ones.
- **Prebuilt binaries on npm and GitHub Releases** for macOS (Apple silicon and
  Intel) and Linux (x86-64 and arm64). `npx @hyperlogue/captain-miao` runs the
  matching native binary with no Rust toolchain and no runtime download.

### Security

- Session state is written owner-only — `0600` files under `0700` directories —
  because state records your prompt text, working directories, and session ids.
  A tree created by an earlier build is tightened in place on the next run.

### Known limitations

- **Remote hosts over SSH are experimental and off by default.** The full
  cross-host lifecycle is implemented but unverified against a real remote host,
  and restart and fork remain local-only. Build with `--features remote` to try
  it; without it the dashboard is strictly local-only.
- **`t` (move window to tab) is unsupported on zellij**, which has no CLI to
  reparent a pane across tabs. The key reports it and the help entry is hidden.
- **Linux binaries are glibc builds** (built against glibc 2.35, so Ubuntu
  22.04+, Debian 12+, RHEL 9+). musl/Alpine needs a source build.

[Unreleased]: https://github.com/hyperlogue/captain-miao/compare/v0.19.1...HEAD
[0.19.1]: https://github.com/hyperlogue/captain-miao/compare/v0.19.0...v0.19.1
[0.19.0]: https://github.com/hyperlogue/captain-miao/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/hyperlogue/captain-miao/compare/v0.17.1...v0.18.0
[0.17.1]: https://github.com/hyperlogue/captain-miao/compare/v0.17.0...v0.17.1
[0.17.0]: https://github.com/hyperlogue/captain-miao/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/hyperlogue/captain-miao/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/hyperlogue/captain-miao/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/hyperlogue/captain-miao/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/hyperlogue/captain-miao/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/hyperlogue/captain-miao/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/hyperlogue/captain-miao/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/hyperlogue/captain-miao/compare/v0.9.3...v0.10.0
[0.9.3]: https://github.com/hyperlogue/captain-miao/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/hyperlogue/captain-miao/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/hyperlogue/captain-miao/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/hyperlogue/captain-miao/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/hyperlogue/captain-miao/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/hyperlogue/captain-miao/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/hyperlogue/captain-miao/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/hyperlogue/captain-miao/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/hyperlogue/captain-miao/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/hyperlogue/captain-miao/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/hyperlogue/captain-miao/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/hyperlogue/captain-miao/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/hyperlogue/captain-miao/releases/tag/v0.2.0
