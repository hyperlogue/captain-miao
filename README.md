<p align="center">
  <img src="assets/logo.jpg" alt="captain-miao logo" width="220">
</p>

<h1 align="center">captain-miao</h1>

<p align="center"><b>Mission control for AI coding sessions in your terminal.</b><br>
Monitor all agent sessions and jump to the window that needs attention.<br>
Remote sessions persist across disconnects and system sleep.</p>

<p align="center">
  <a href="https://www.npmjs.com/package/@hyperlogue/captain-miao"><img src="https://img.shields.io/npm/v/@hyperlogue/captain-miao?color=orange&amp;logo=npm&amp;label=%40hyperlogue%2Fcaptain-miao" alt="npm version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="license: MIT"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey" alt="platforms: macOS, Linux">
</p>

<img src="assets/dashboard.png" alt="captain-miao dashboard in Kitty with 15 active and waiting agent sessions">

https://github.com/user-attachments/assets/49709d95-c30a-4390-be64-d52f6b95a751

## Quick start

Install captain-miao and at least one [supported agent](#supported-agents):

```sh
npm install -g @hyperlogue/captain-miao
```

You can also run `npx @hyperlogue/captain-miao` after terminal configuration.
[Prebuilt binaries](https://github.com/hyperlogue/captain-miao/releases) are available for macOS and Linux.

**1. Configure your terminal**

| Terminal                                   | Preparation                                                                   |
| ------------------------------------------ | ----------------------------------------------------------------------------- |
| [Kitty](https://sw.kovidgoyal.net/kitty/)  | Enable remote control as shown below. Then restart Kitty.                     |
| [zellij](https://zellij.dev/) ≥ 0.44       | Start inside a zellij session. Requires no extra configuration.               |
| [tmux](https://github.com/tmux/tmux) ≥ 3.2 | Start inside a tmux session. Requires no extra configuration.                 |
| [Ghostty](https://ghostty.org/) ≥ 1.3      | macOS: permit AppleScript Automation when prompted. No transcript preview.    |
| [iTerm2](https://iterm2.com/) ≥ 3.0        | macOS: permit AppleScript Automation when prompted. Plain-text previews only. |

For Kitty, add these lines to `~/.config/kitty/kitty.conf`:

```conf
allow_remote_control socket-only
listen_on unix:/tmp/captain-miao-kitty
```

These settings allow socket access to control Kitty windows.
For higher security, use [password authorization](https://sw.kovidgoyal.net/kitty/remote-control/).

**2. Start the dashboard**

```sh
cd /path/to/your/project
miao
```

Press `o` to start a session with the selected host, directory, and agent.
If no session is selected, `o` opens the directory picker.
Press `O` to open the directory picker with the selected session's directory,
agent, and host preselected. With no session selected, it uses your saved
agent and host defaults.

Slow actions run in the background. If an action exceeds 0.8 seconds,
a bottom-right progress notification appears. The notification clears
when results appear. Actions like Git push report success explicitly.
Errors remain until dismissed. Dismissing progress does not cancel the action.
Press `x` to dismiss notifications, oldest first. Press `Esc` to close panels,
clear input, and dismiss notifications.

The Git detail panel checks the configured upstream when opened and about once
per minute while viewed. Checks fetch history without moving branches or changing
the working tree; local changes refresh every 15 seconds. Sync counts describe
the last checked upstream. A check mark requires a recent successful check;
`not checked`, `stale`, and `check failed` identify unverified or older results.
Remote-host checks use the same scoped SSH-agent forwarding as Git pull.


On macOS, system wake or network changes trigger an immediate connection check.
The check waits three seconds before reconnecting stalled links.
Recovery requires active Wi-Fi or VPN.

The `O` popup opens with directory search focused. Each numbered result
shows the directory name first and its parent path alongside. A chevron
marks keyboard focus. When focus moves to settings, a dot marks the
directory where `Enter` will start the session. Type to filter recent
paths and see matching folders from the selected host. A loading indicator
appears while results are pending. Use ↑ and ↓ to scroll. Press `Tab` to
fill the highlighted directory with a trailing slash and keep typing.
→ at the end of the input also completes. `Ctrl-l` fills the parent and
`Ctrl-d` forgets a recent directory.

`Ctrl-1` through `Ctrl-6` pick a numbered directory on the current screen
and focus Host. If your terminal cannot distinguish Ctrl-number keys,
highlight a directory with the arrows and press `Ctrl-o`.

`Ctrl-o` switches between search and settings. Settings shows yellow row
numbers and shortcut letters on the focused row. Bold values mark the
current selections. Jump to Host, Harness, Model or Effort with `1`–`4`.
Use ↑/↓, `k`/`j` or
`Ctrl-p`/`Ctrl-n` to move between rows. Use ←/→, `h`/`l` or
`Ctrl-b`/`Ctrl-f` to change the selection and stay on the row.
A shortcut letter (`qwerasdf`) selects and advances. `[` and `]` change pages.
`Enter` launches from either pane. `Esc` returns to search, then closes the
launcher.

From either pane, `Ctrl-y` cycles visible models and `Ctrl-r` cycles the
selected model’s reasoning effort. Both wrap through `Default` without
moving focus. Changing models keeps the effort if the new model supports it.

From search, `Ctrl-t` and `Ctrl-h` cycle harnesses and hosts. For harnesses
that support worktrees, press `Ctrl-g`, optionally type a name, then press
`Enter` to accept or `Esc` to disarm. Press `Enter` again to launch.

On a pooled local or SSH host running a Tower daemon with
`session.launch-options.v1`, the launcher shows installed harnesses in
preference order. Select a model to see its supported effort levels.
Tower reads the host’s model catalogs for Claude Code and Codex.
Claude Code shows versioned names when its local catalog is available.
When you open `O`, the launcher preselects the focused session’s model
and effort if available. A hidden or unavailable model leaves both at
`Default`. If only the effort is unavailable, the model stays selected.
Pressing `Enter` while those choices load waits for the catalog.
Another keystroke cancels the pending launch.
Changing host or harness clears both overrides. Older daemons and direct
local launches use the harness defaults.

Press `m` in launcher settings or on a harness in **Preferences → Agents**
to manage model visibility. Use ↑ and ↓ to move, `Space` to hide or show
a model, `r` to show all models for that harness, and `Esc` to return.
Changes are saved immediately and apply across hosts. In Preferences,
`Ctrl-h` cycles the host whose catalog you see.

Miao requests the whole catalog once per host and reuses it for five
minutes or until Tower reconnects. Switching harnesses and reopening the
launcher use the same result. Tower also caches discovery for five minutes,
so installation changes can take up to ten minutes to appear.

Press `r` to resume a conversation. In the picker, press `Ctrl-o` to filter
by agent and host (`0` for all, `qwertyuiop` per agent). Press `Enter` to apply
filters, or `Ctrl-o` to resume the selected session.

The resume picker caches results in memory. It displays cached sessions
immediately and refreshes them in the background. Search filters and selections
persist during refresh. If refresh fails, cached sessions remain visible.
Process restarts clear the cache.

The dashboard highlights sessions that need attention.
Press `s` to select the next highlighted session.
Press `Enter` to focus its window.
In Ghostty, start agents from the dashboard.

## Why captain-miao

- **Keep your terminal environment.** Sessions run in native windows, tabs, or panes.
  Fonts, themes, and key bindings remain unchanged.
- **Keep global settings clean.** Managed sessions use isolated tracking hooks.
  Configuration files like `~/.claude/settings.json` and `~/.codex/hooks.json` remain untouched.
- **Persistent remote sessions.** `miao-server` runs agents in a [shpool](https://github.com/shell-pool/shpool) PTY pool.
  Sessions survive network drops and client sleep.
  Enable clipboard sharing to paste local images with `Ctrl-V`.

## Supported agents

The ✓ mark indicates stable integrations in both support tables.
Other integrations have API limitations or less testing.

| Agent                                                        | Stable | Support notes                                                                                    |
| ------------------------------------------------------------ | :----: | ------------------------------------------------------------------------------------------------ |
| [Claude Code](https://claude.com/claude-code)                |   ✓    | Configures tracking hooks per session.                                                           |
| [Codex](https://github.com/openai/codex)                     |   ✓    | Uses a managed native profile or shared app-server. Do not use native `--profile`.               |
| [Grok Build](https://github.com/xai-org/grok-build)          |   ✓    | Uses a dedicated hook file. The session row does not show the worktree name.                     |
| [Antigravity](https://antigravity.google/docs/cli/reference) |   ✓    | Tracks model, context, approvals, cancellations, and background tasks.                           |
| [Reasonix](https://github.com/esengine/DeepSeek-Reasonix)    |        | Does not show token or model columns.                                                            |
| [Kimi Code](https://github.com/MoonshotAI/kimi-code)         |        | Does not support session fork or worktrees.                                                      |
| [opencode](https://github.com/anomalyco/opencode)            |        | Uses a generated plugin. Does not support worktrees or background-task tiers.                    |
| [Pi](https://github.com/earendil-works/pi)                   |        | Supports resume picker, fork, and context tracking. Does not track approval states or worktrees. |
| [omp](https://github.com/can1357/oh-my-pi)                   |        | Tracks approvals, decisions, plan reviews, and background tasks. Does not support worktrees.     |

Antigravity uses isolated configuration copies for managed sessions, preserving
custom status lines. Global configuration changes apply on the next launch.

The detail panel appends reported effort levels to model names (for example,
`Opus 4.8 (high)`). Claude Code, Codex, Pi, and omp supply effort data.

## Supported terminals

| Terminal                                   | Stable | Support notes                                                                   |
| ------------------------------------------ | :----: | ------------------------------------------------------------------------------- |
| [Kitty](https://sw.kovidgoyal.net/kitty/)  |   ✓    | Full support, including stacked windows and styled previews.                    |
| [zellij](https://zellij.dev/) ≥ 0.44       |   ✓    | Supports floating panes and styled previews. Cannot move sessions between tabs. |
| [tmux](https://github.com/tmux/tmux) ≥ 3.2 |        | One window per session with styled previews. No stacked layout.                 |
| [Ghostty](https://ghostty.org/) ≥ 1.3      |        | macOS only. Start agents from the dashboard. No transcript preview.             |
| [iTerm2](https://iterm2.com/) ≥ 3.0        |        | macOS only. Shows plain-text previews of the active screen.                     |

## Key bindings

The six most frequent shortcuts:

| Key                  | Action                                                                     |
| -------------------- | -------------------------------------------------------------------------- |
| `j` / `k`, `↑` / `↓` | Navigate sessions.                                                         |
| `Enter`              | Focus the window of the selected session.                                  |
| `o` / `O`            | Start session with selected host, directory, and agent / choose directory. |
| `r` / `f`            | Resume a conversation / fork the selected session.                         |
| `X`                  | Stop the selected session.                                                 |
| `s`                  | Select the next session that requires attention.                           |

Press `?` to view all key bindings.
Press `,` to open preferences.

Background commands count as **Task** by default. Dev servers and watchers
(such as `npm run dev` or `cargo watch`) count as **Idle**.
A session becomes Idle only when all background commands are Idle.
Foreground turns and approval prompts keep their own status.

Press `Space t i` to override command classifications.
Configure rules in **Preferences → Idle tasks**:

- `Enter`: Edit pattern.
- `t`: Toggle Task/Idle.
- `a`: Add rule.
- `d` or `r`: Remove override.

Patterns match complete command strings. Use `*` as a wildcard and `\\` to escape
literal characters. Custom rules override defaults across all hosts.

Restart selected (`Space e`) and restart all (`Space E`) work in any session
status after confirmation, including while an agent is working or waiting for
input. A saved conversation id is required. Restart waits for the previous
session to end before its replacement resumes the conversation. If the host
cannot confirm removal, the dashboard reports an error. Resume also refuses
conversations still managed on the selected host.

## Remote sessions

Press `Space h` to add an SSH host and configure `miao-server`.
Remote sessions continue running when your network drops or your computer sleeps.
During automatic reconnection, each session keeps its last known status.
The Sessions title shows `↻ reconnecting` and the number of queued commands.
You can keep working on other hosts while the list refreshes.

Queued commands run against their original sessions after the server confirms
the current list. If a session has ended or been replaced, the dashboard skips
the command and tells you why. For example, pressing `X` twice queues one close.
The queue holds up to 64 commands. Quitting clears it. Manually disconnecting
a host or changing its connection settings cancels that host's commands.

Press `Enter` on a detached session to reconnect.
In the Hosts panel, press `c` to disconnect an SSH connection, and `c` again to reconnect.
Remote pooled sessions continue running while disconnected.
Closing a window terminates the session by default.
To detach instead, set `[remote] on_window_close = "detach"` in `~/.config/captain-miao/config.toml`.

## How it works

- **Local sessions:** `miao launch <agent>` wraps the agent process and records
  hook events to status files. The dashboard reads these files and controls terminal focus.
- **Remote sessions:** The agent runs inside a `miao-server` PTY pool on the SSH host.
  The server streams status updates over SSH. If the network drops, the agent
  continues running. Press `Enter` on the session to reconnect.

### Launching inside a development container

When the dashboard runs inside a container and the terminal runs on the host,
set an executable wrapper in `config.toml` for direct-local session launches,
resumes, and restarts. Choose a script path and project directory that the
terminal host can access.

```toml
[launcher]
local_wrapper = "~/.local/bin/miao-in-dev"
local_wrapper_passthrough_env = ["CONTAINER_ID"]
```

Make the script executable with
`chmod +x ~/.local/bin/miao-in-dev` and give it this content:

```sh
#!/bin/sh
exec distrobox enter "${CONTAINER_ID:?Start miao inside Distrobox}" -- "$MIAO_LAUNCHER" "$@"
```

The wrapper inherits the terminal host’s environment. List names in
`local_wrapper_passthrough_env` to copy their values from the dashboard. The
list defaults to empty. Unset names are skipped, and empty values are preserved.
These values travel in the terminal launch command and can be visible in
process listings. `MIAO_LAUNCHER` always names the dashboard’s executable
inside the container. The arguments begin with `launch` and include the agent,
project directory, and any session options.

To enter the same box in a work tab, edit **localhost → Work tab command** in
the hosts panel and enter `distrobox enter dev` (replace `dev` with your box name). Pressing `w` opens the tab in
the project directory. As on SSH hosts, the command receives `MIAO_WORKDIR`
and the stable `MIAO_WORKSPACE` name. Success closes the tab, and failure
opens a login shell. Clear the field to use the default shell.

### Tower backend (experimental)

Set `TOWER_INTEGRATION=1` (or the older `CAPTAIN_MIAO_TOWER=1`) before starting `miao` to run local sessions on
[Tower](https://github.com/hyperlogue/tower)'s launcher instead of the built-in
one. New and restarted local sessions then start on Tower.
Sessions started earlier keep running and show `↻` after their status; restart
an idle one to move it to Tower.

Antigravity sessions on Tower need Tower's hook plugin. Run
`tower-cli hooks install antigravity` once on each host, as the user running
the agent. Without the plugin, a launch or resume stops and shows that command.

Fresh native Codex sessions show **Idle** once the process has started and
before its first hook reports activity: Codex can defer that hook until the
first prompt. This display convention does not confirm startup has finished.
Other Tower `unknown` statuses show **Unknown**; **Starting** is reserved for
Tower's explicit startup status.

SSH hosts default to the built-in launcher. To use Tower on an SSH host, edit
that host in the hosts panel, toggle **Tower integration** with Space, and
press Enter to save. With the environment flag on, new and restarted sessions
on that host use its Tower daemon. With `[launcher] pooled = true`, this
machine's new sessions also run under its own
Tower daemon, so a machine used both as a desktop and as an SSH host shows the
same Tower sessions to its own dashboard and to remote ones. Embedded Tower
sessions started without pooling are not listed in pooled mode. Before
launching there, Miao finds a working `tower-cli` on the host (login shell
`PATH`, then `~/.cache/captain-miao/tower/`). A daemon already running is used
when it speaks this Miao's Tower protocol. When none runs, a `miao` built with
`cargo xtask dist --tower` uploads the Tower it carries to
`~/.cache/captain-miao/tower/` and starts its daemon in the background. Tower
starts its own terminal pool. The hosts panel reports Tower’s connection and
version. If Tower is unavailable, the host shows the connection error and
retries.

On an opted-in SSH host, Tower replaces `miao-server` for the session list,
resume history, host metrics and Git operations. Tower can also supply recently
used working directories. For directory suggestions and the directory check before
launch, Miao runs shell commands over its existing SSH connection. Typing
`~/.sys` shows matching hidden directories in the remote home.
Shell work tabs and configured port forwards reuse the same SSH connection.
Enable clipboard sharing on the host to paste local images into an attached
Tower terminal on a daemon that advertises image clipboard support.
With clipboard sharing on, a session tab that opens while the connection is
down waits up to 30 seconds for the host to reconnect.
Existing sessions in the host’s built-in pool keep running. Switch the host
back to the built-in launcher to see and manage them again.

Git status uses the host’s local tracking refs. Before pushing, Miao shows
the destination and exact commit Tower will push. Tower blocks pulls into a
checkout while an active session is using it.

Codex sessions on a Tower daemon always use **app-server**, including resumes
and forks. The hosts panel shows **app-server (Tower)**. The resume picker uses
the host's Tower endpoint, configured in `$XDG_CONFIG_HOME/tower/config.toml`
(default `~/.config/tower/config.toml`). Direct-local Tower uses Miao's
**Codex connection** and **Codex endpoint** settings.

On a pooled host using Tower, selecting a conversation already running in a
Tower terminal focuses its window or attaches a new window to the same
worker. If another launcher registered the conversation, Miao shows its Tower
ID and status. For Codex, Tower reports the session mode. The detail panel
shows connection status as unavailable when Tower supplies no health report.

Turning off Tower integration restores the built-in launcher. Miao can still
observe and attach to existing Tower sessions while their daemon is running.
Starting a Tower daemon requires enabling the integration.

## License

MIT. See [LICENSE](LICENSE).
