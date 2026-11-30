# Tower and legacy Miao backends on Linux

This report records the November 29 baseline. The [follow-up measurements and regression results](follow-up.md) cover the fixes, the daemon-backed Codex policy, and the warm SSH launch profile.

Tower published ordinary Claude status changes about half a second sooner than legacy. Warm SSH attachment took 47 ms longer at the median, and an attached Tower session used about 21 MiB more peer memory. Both backends completed every standard real-agent turn. The most serious finding was shared. Detaching and reattaching with the default window-close policy could terminate a remote worker. Tower also lost dashboard flag edits, could leave the local dashboard stale after a correct disk write, and selected a different Codex execution mode over SSH.

Miao `56d648ee` (0.18.0), Tower `239e6a49`, native x86-64 release builds. Tests ran on November 29, 2026, US Eastern time. Direct-local means the dashboard launches the agent on the user's terminal. SSH means a dashboard connects to a separate login environment and attaches a local terminal to a peer-owned PTY. The pooled-localhost control used this machine’s daemon and a local socket.

## Direct-local latency

Each cell gives the median and nearest-rank p95 in milliseconds. There were 24 paired launches per backend. The order alternated by pair. Each launch got fresh state, the same Python Claude fixture, a controlling PTY, and a real Miao-injected hook command. We timed process entry separately from the first persisted record that identified the agent. For repeated prompts the table uses the first prompt of each launch.

| Operation | Legacy | Tower |
| --- | ---: | ---: |
| Launch to fixture entry | 89 / 110 | 95 / 117 |
| Launch to identified idle session | 602 / 625 | 106 / 129 |
| First prompt to persisted Active | 513 / 515 | 10 / 13 |
| Stop hook to persisted Idle | 512 / 514 | 9 / 12 |
| First prompt hook subprocess runtime | 10 / 12 | 10 / 13 |
| Stop request to launcher exit | 6 / 9 | 8 / 11 |

Tower published the first prompt faster in all 24 pairs. The median paired saving was 503 ms. Legacy coalesces ordinary state changes on a 500 ms trailing timer. It can flush immediately on entry into an actionable state. For example, the four approval requests took a median of 10 ms on legacy and 11 ms on Tower. Direct stop used SIGTERM for legacy and the authenticated local control socket for Tower. [Legacy write throttle](../../../crates/cm-core/src/agents/hooked.rs)

Every direct launch preserved the working directory, controlling terminal, launcher and agent identities, passthrough arguments and private state-file mode. All 48 stops removed the worker, record and control sockets. All 104 hook events per backend reached disk. The four extended pairs exercised tool use, approval, decision, compaction and model/effort changes. Tower retained the previous tool name after the next prompt and stop in all four. Legacy cleared it.

## SSH latency

Four pairs of fresh SSH environments ran seven sequential sessions apiece. Block order alternated. We separated each dashboard's first launch from the six that followed. The Tower daemon was already running before the dashboard began, its terminal pool started on demand, and Miao discovered or started its own host daemon. Every one of the 56 launches reached the intended backend, produced interactive PTY output, transitioned Active → Idle, and ended its worker on explicit close.

| Warm SSH operation, median / p95 (ms), 24 per backend | Legacy | Tower |
| --- | ---: | ---: |
| Confirm workdir to fixture entry | 224 / 278 | 291 / 331 |
| Confirm workdir to observed attached PTY | 281 / 312 | 328 / 378 |
| Prompt hook start to Active on dashboard | 471 / 506 | 59 / 146 |
| Stop hook start to Idle on dashboard | 539 / 557 | 113 / 147 |
| Explicit close to binding and pane gone | 86 / 119 | 52 / 71 |

On the first launch in each block, median time to observed attach was 350 ms legacy and 366 ms Tower. Median time from dashboard start to its first Miao-server snapshot was 905 and 910 ms. That snapshot establishes host connectivity. The separate PTY and hook checks establish session readiness. The last row times the UI teardown. Each trial also verified the worker's exit over SSH.

A latency relay added 25 ms in each direction without restricting bandwidth or dropping packets. Median authenticated SSH echo changed from about 0.2 ms to 52–53 ms in the two guests. All six sessions per backend passed. For the five warm sessions, median time to fixture entry was 372 ms on legacy and 469 ms on Tower. Prompt-to-Active on the dashboard was 389 and 82 ms, and Stop-to-Idle was 561 and 100 ms. The first prompt follows startup and can land partway through a pending legacy write timer, so comparisons across link settings are sensitive to event ordering.

### Cold deployment to an empty SSH peer

We bundled the optimized native binaries into a second dashboard and gave each backend a new peer with no usable Miao or Tower executables on PATH, no cached builds and no existing daemon. Legacy installed Miao-server. Tower mode installed Miao-server plus all three Tower companions. Both launched an agent, answered over the PTY, processed hooks and stopped it. We verified SHA-256 hashes of every installed executable, the server marker and Tower’s current-build link. Each second dashboard reused unchanged files and the original daemon PIDs. No staging files remained.

There was one cold deployment per backend. From dashboard start to the first Miao-server snapshot took 1.46 s on legacy and 1.47 s on Tower. On a fresh dashboard against the same provisioned peer it took 0.12 s for each. From confirming the first session to fixture entry took 286 and 357 ms respectively. The snapshot and first attach are separate boundaries, and the two backends can provision in parallel with dashboard startup. These figures are end-to-end observations on loopback.

## Concurrency and memory

Each burst used one shared direct-local state root, distinct PTYs and a unique native ID and prompt per worker. Each backend completed two bursts at each size. Every worker received the correct prompt, reached idle and exited with its record removed. Launch-to-entry includes starting the fixture processes. PSS is proportional set size, which divides shared pages among the processes using them.

| Concurrent sessions | Legacy, all Active (ms) | Tower, all Active (ms) | Legacy launcher PSS (MiB) | Tower launcher PSS (MiB) |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 512–524 | 10–15 | 6.7 | 7.8 |
| 8 | 515–520 | 15–17 | 15.5–15.6 | 17.9–18.0 |
| 16 | 533–541 | 36–40 | 23.7–23.8 | 27.9 |

At 16 sessions, all fixtures entered within 280–314 ms on legacy and 283–316 ms on Tower. The launchers used 128 and 144 threads respectively. Neither group accrued a CPU tick over the three-second idle intervals. The tick resolution was 10 ms.

The SSH peer kept Miao's host daemon in both configurations. With one idle agent attached, the legacy components totaled **9.3 MiB PSS in three processes**. Tower totaled **30.3 MiB in five processes**, including the daemon, terminal pool, attach client and supervisor. Before the first open, totals were 6.3 and 19.1 MiB. After the last close they were 7.3 and 23.5 MiB. These are single snapshots of the backend processes. They exclude the agent, SSH and dashboard. The one-session samples accrued two CPU ticks on legacy and zero on Tower in three seconds. That interval gives little precision for comparing idle CPU use.

## Dashboard correctness

| Scenario | Observation |
| --- | --- |
| Direct-local coexistence | With both launchers alive, enabling Tower and subsequently disabling it preserved both rows and both workers. The restart badge moved to the other backend each time. Closing the Tower row with the flag off preserved the legacy worker. Closing both removed both records. |
| Local pin and follow-up | Legacy persisted the pin, cleared attention and retained its pin after dashboard restart. On Tower the pin disappeared after refresh, and clearing the completion indicator left it raised. The Tower notes file received neither change. |
| Claude compaction | Both hook pipelines received PreCompact and PostCompact. Legacy rendered **Compacting → Compacted**. Tower saved the correct detail phases but rendered **Active → Idle** on the real dashboard. |

The production dashboard routes direct-local background flag writes to `cm_core::backend::LocalBackend`. Its remote operation sends `SetSessionFlags` to Miao's host daemon. The backend dispatcher already has Tower tag and attention operations, but these dashboard paths bypass it. Tower's documented manual action is to clear an existing attention indicator. [Dashboard flag writes](../../../src/app/mod.rs) · [Backend flag dispatch](../../../src/backend/mod.rs) · [Tower semantics](../../agent-guides/sessions.md)

**A correct local Tower record could leave the dashboard stuck on Unknown.** In one optimized flag-switch run, the dashboard still lacked the native ID and prompt after 25 s. The generation file already held the correct native ID, prompt and working status. In a follow-up with eight fresh homes, seven rows were stale at four seconds, and one displayed Active within 214 ms. All eight records were correct on disk. All seven stale displays updated within 0.5 s of a read-only inspection of the Tower state, without another hook. Kernel watches covered the session and generation directories when inspected. Opening a watched file can itself wake this watcher. We did not establish which notification or snapshot race caused the original stale display. The direct-local timing table measures persisted state. [Tower watcher](../../../src/tower.rs) · [Local snapshot worker](../../../src/backend/local_snapshot.rs)

Tower's row conversion handles top-level compaction status strings. The Claude events in this study instead produced `working` with `phase=compacting` and `idle` with `phase=compacted`. The conversion consults the phase for background activity and loses the compaction distinction. [Row conversion](../../../src/tower.rs)

## Real Codex and Claude turns

We ran Codex CLI 0.172.0 and Claude Code 2.1.331 against scripted Responses and Messages endpoints in the guest. The provider returned a unique marker absent from the prompt. All **24 direct-local** trials (batch and interactive) and **12 interactive SSH** trials reached the endpoint and displayed the expected reply. Direct-local records contained the native session ID in all 24 trials. All 12 batch runs exited successfully and removed their records.

Each table cell is the median of three fresh interactive launches, in seconds. The clock starts at local tmux launch or confirmation of the SSH working directory. “Composer” is the observed input prompt. “Reply” includes client initialization, scripted keyboard input, the 800 ms provider hold and rendering.

| Agent and path | Legacy composer / reply | Tower composer / reply |
| --- | ---: | ---: |
| Codex, direct-local | 0.38 / 1.65 | 0.37 / 1.59 |
| Claude, direct-local | 1.05 / 2.45 | 0.88 / 2.28 |
| Codex, SSH | 0.61 / 1.84 | 2.98 / 4.11 |
| Claude, SSH | 1.07 / 2.44 | 1.29 / 2.59 |

**The SSH backends selected different Codex execution modes from the same peer config.** With `[codex] mode = "native"`, legacy launched native Codex in all three sessions. Tower launched a non-TTY app-server process and a TTY `codex --remote` client in all three, and its daemon recorded `mode=app-server`. Direct-local respected native mode on both paths. Miao's direct Tower launch passes the selected mode. The SSH `session.open` request omits it. The SSH timing above measures the resulting user experience and includes that mode difference. [Direct mode selection](../../../src/tower.rs) · [SSH open parameters](../../../src/backend/tower_remote.rs)

As a control, we set both hosts to app-server mode and prestarted the real Codex daemon before measuring the launch. All six control turns succeeded and both backends recorded app-server mode. Median direct-local launch to reply was 1.41 s on both (two trials each). The single warm SSH pair was 1.73 s legacy and 1.61 s Tower. Daemon prestart itself took 2.1–3.5 s across these trials. The cold native-config gap is consistent with paying for a different process and startup path.

In a separate direct-local negative control, the host configuration contained an invalid Codex mode. Legacy reported the TOML error and made no model request. Tower used its native default and completed the turn. The direct Tower path uses `unwrap_or_default()` on the configuration read. [Tower configuration handling](../../../src/tower.rs)

**On a fresh profile, legacy Claude could stay Active after its turn finished.** All three interactive local and all three SSH legacy trials still showed Active three seconds after the reply. Tower returned to Idle in all six. In a separate direct run, Claude’s own PID file reported idle at 2.41 s, just before the reply appeared. Miao’s legacy record still said Active when shutdown began at 14.48 s. Tower’s record and Claude’s PID file both returned to idle in the corresponding control. Precreating just the empty `.claude/sessions` directory before launch changed the result. Claude reported idle at 2.36 s and legacy published Idle at 2.75 s. The legacy launcher attempts to install this per-PID file watch once and falls back to the immediate parent directory. The control supports a missing watch on first launch with a fresh profile. [Legacy Claude observations](../../../crates/cm-core/src/agents/claude.rs) · [Hook processing](../../../crates/cm-core/src/agents/hooked.rs) · [File watcher setup](../../../crates/cm-core/src/agents/hooked/watch.rs)

Both agents exited with status 0 and removed their records after terminal EOF in the quiet direct-local controls. Codex sent two marker-bearing requests from one interactive input on each backend. The first contained the exact prompt as the last user message. The second contained the marker inside a different message and arrived before the reply or shutdown. We counted one rendered user turn per trial.

## SSH controls and recovery

The host's authoritative state exposed a difference that a screen-only pin test missed. On legacy, toggling the pin changed `session-flags.json`, clearing attention changed the same record, and the results survived dashboard restart. On Tower, the dashboard immediately showed the pin and hid the attention dot, but the Tower daemon still reported `tags=[]` and `needs_attention=true`. Restarting the dashboard restored the dot and removed the pin. Both workers survived the dashboard restart and answered through their PTYs.

**Rapid explicit detach and reattach could end the remote session on either backend.** In the release test, we pressed `D`, waited for the old pane and binding to disappear and the free-terminal indicator to appear, then pressed Enter. With the default `on_window_close = "close"`, both legacy workers and both Tower workers tested this way died before any `X` keypress. One replacement Tower PTY had already echoed a fresh token. That distinguishes the failure from a worker that never started.

Waiting two seconds after the free-terminal indicator appeared also lost both workers per backend. With the dashboard explicitly focused before the shortcut, immediate reattach lost one of two legacy workers and both Tower workers. Across these small timing-sensitive groups that is **5/6 legacy and 6/6 Tower**, with independent PID checks. Focused explicit detach **without reattaching** preserved the worker and row at 0, 2 and 5 seconds in all eight controls, across both backends and both window-close settings. With the close policy changed to detach, four of four workers survived the dedicated SSH reattachment comparison. These counts describe the tested sequence and do not estimate its field frequency.

Earlier release probes using detach-on-close found the replacement pane disappearing on both paths. Miao's debug trace showed a new pane followed by another `kill-pane`. A plausible mechanism is a late wrapper report from the retired window. The handler finds the current binding by host and session token, which reattachment reuses. A live status-129 report can queue a close one second later. Attributing a specific queued report would require per-window instrumentation. [Detach report handling](../../../src/app/mod.rs)

Deliberately dropping the SSH master was a different outcome. With detach-on-close, both workers survived, the dashboard received a new server snapshot in 1.19 s on legacy and 1.23 s on Tower, and each returned a PTY echo using its original token and PID in 1.51 s. Each backend had one recovery trial.

Pooled localhost also completed three ordinary sessions per backend using the local pool socket. In the two explicit detach/reattach probes per backend with detach-on-close, both Tower sessions returned a working PTY on the first attempt. Both legacy sessions needed a second Enter. All six workers exited on explicit close.

## Reproducing the study

The [study capsule](study.tar.gz) contains the Python drivers and run-level JSON. The [latency samples](samples.csv) are plain CSV, with scenario, backend, guest block, trial number, timing boundary and milliseconds. All trace content came from synthetic workspaces. The archive contains no binaries or user login material. Under `results/`, `direct` and `timed-ssh-*` contain the primary latency samples. The earlier `ssh-*` series included immediate reattach and stopped on a missing replacement pane. It is retained as failure evidence. The `mixed` and `mixed-repeat` traces capture the intermittent stale row and a completed feature check. For the quiet-turn controls, `quiet` contains the verified Codex turns and `quiet-claude` contains the verified Claude turns. The initial quiet Claude driver failed to enter the prompt, so its zero-request rows were excluded.

From the Miao checkout at the revision above, use the repository's Nix development shell on native x86-64 Linux. The lab requires Bubblewrap with working user/PID/network namespaces, OpenSSH client and server, tmux, Python 3.14, ncurses terminfo and the two agent CLIs in Nix store packages. The build example assumes the locked dependency sources are cached.

```sh
nix develop --offline
cargo build --release --locked --offline -p captain-miao -p captain-miao-server
tower_manifest=$(cargo metadata --locked --offline --format-version 1 |
  jq -r '.packages[] | select(.name == "tower-launcher") | .manifest_path')
tower_root=$(dirname "$(dirname "$(dirname "$tower_manifest")")")
cargo build --release --locked --offline --manifest-path "$tower_root/Cargo.toml" --target-dir "$PWD/target" \
  --bin tower --bin tower-cli --bin tower-terminal-pool

study_dir=$(mktemp -d)
tar -xzf docs/research/tower-backends/study.tar.gz -C "$study_dir"
for group in latency scale agents recovery; do
  python3 "$study_dir/lab/measure.py" "$group" "$study_dir/new-results"
done
python3 "$study_dir/lab/summarize.py" "$study_dir/new-results" "$study_dir/new-samples.csv"
python3 "$study_dir/lab/inspect_results.py" "$study_dir/new-samples.csv"
```

Each guest starts from an empty mount tree, PID namespace, home, working directory, SSH keys and Miao state. Only the selected executables, their Nix runtime closures, study scripts and output directory are mounted. The guest verifies that its only interface is loopback and that it has no default route. The peer runs a real OpenSSH server in a second mount/PID namespace with its own login directory and passwd view. It cannot see the client key. Client and peer share a kernel clock and a synthetic working directory for independent fixture observations. CPU scheduling, filesystem page cache and the underlying kernel are shared with the host.

The SSH fixture uses the normal dashboard picker, host configuration, SSH master, socket forwards, real attach executable and pooled PTY. It checks the selected backend, binding key, PTY echo, dashboard state and worker PID. The local timing fixture uses a controlling PTY with a synthetic terminal-presence flag. Separate tmux probes exercise real dashboard interaction. The remote dashboard used two Tokio workers. Direct-local launchers used their default worker count. For the real-agent checks, fresh configs point at a loopback Responses or Messages endpoint. Each trial submits a unique prompt and requires the matching request plus a response marker visible on the terminal. The provider intentionally holds each matching response for 800 ms.

These measurements describe one Linux machine, one toolchain, two CLI versions and synthetic workloads. They cover neither provider inference speed nor production WAN bandwidth, packet loss, cross-architecture deployment, upgrades of a running incompatible daemon, or long-running session histories. Primary timing trials ran serially after the release builds finished. Some later correctness controls ran concurrently in distinct guests. There was no CPU pinning or host-wide cache flush. Small differences in launch time can vary on another machine.

For the cold-deployment cases, build a second dashboard with the study's optimized native payloads. The guest hides all preinstalled Miao and Tower executables from the SSH peer. Retain the thin release binaries under the original target directory.

```sh
python3 "$study_dir/lab/cold_bundle.py" --bin target/release --out "$study_dir/payloads"
CARGO_TARGET_DIR="$study_dir/bundled-target" \
CM_SERVER_PAYLOAD_MANIFEST="$study_dir/payloads/server.tsv" \
CM_TOWER_PAYLOAD_MANIFEST="$study_dir/payloads/tower.tsv" \
cargo build --release --locked --offline -p captain-miao

for backend in legacy tower; do
  python3 "$study_dir/lab/lab.py" \
    --dashboard "$study_dir/bundled-target/release/miao" \
    --out "$study_dir/new-results/cold-$backend" cold_study --backend "$backend" --cold
done
python3 "$study_dir/lab/lab.py" --out "$study_dir/new-results/quiet" turn_diagnostic --quiet 12
python3 "$study_dir/lab/lab.py" --out "$study_dir/new-results/quiet-claude-existing" turn_diagnostic \
  --agent claude --backend legacy --quiet 12 --precreate-claude-session-dir
python3 "$study_dir/lab/verify_study.py" "$study_dir/new-results"
```
