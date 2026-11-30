# Tower integration follow-up

Daemon-backed Tower uses Codex app-server for new sessions, resume and fork on both SSH and pooled localhost. Direct-local Tower uses the mode and endpoint in Miao’s Codex settings. A malformed setting stops the direct Codex launch with a visible error. Session listing, flags and stop continue to use the records of the owning backend. [Codex settings](../../codex-app-server.md)

The November 30 follow-up used native x86-64 Linux release builds of Miao `6937722` and pinned Tower `239e6a49`. Every guest created its own homes, session stores, PTYs and SSH keys. The network namespace had only loopback. The real Codex CLI contacted a deterministic Responses endpoint inside the guest. The runs used no personal credentials. [Baseline and isolation design](README.md)

## Correctness

| Operation | What the end-to-end check observes |
| --- | --- |
| Codex history over SSH and pooled localhost | Miao was set to native and an external app-server used a separate Codex home. On each transport we created a thread, completed a turn, closed it, and immediately resumed it from the dashboard picker. The resumed PTY answered a second turn in the original transcript and kept both the Tower and Codex IDs. Forking from the focused row opened a PTY with its own thread ID, the parent ID and both earlier turns. It answered a third prompt independently. The native home had no rollouts. |
| Local dashboard refresh | In 12 fresh homes, the dashboard switches from legacy to Tower while a legacy worker stays live. In another six, the first Tower session starts in a separate terminal while the dashboard remains in legacy mode. The dashboard must show the new prompt and Active state before the test reads a Tower record or sends a second hook. |
| Pin, attention and compaction | The direct-local mixed-backend test checks both owners and restarts the dashboard. The SSH and pooled Tower tests read tags and attention from the daemon after each action and after dashboard restart. Direct Claude sessions on both backends must show Compacting and then Compacted. |
| Replacement and manual close | Detach with D and immediately reattach with Enter under the close policy. Verify the original PID, the binding token, fresh output and an input echo on the replacement PTY after the close grace. Physically close an SSH attach pane under each policy. The close policy must end the worker, and the detach policy must preserve a working replacement PTY. |

All 24 rapid replacements reattached on the first Enter and kept the original worker. All four physical pane closes honored the selected policy. All 18 local refresh cases showed the correct prompt and Active state within 238 ms of hook acknowledgement, before diagnostic reads. Pin, attention and compaction checks passed, including the dashboard restarts.

The dashboard uses the server executable to attach to legacy pooled sessions. We also tested the standalone `miao-client attach` on six pooled workers. All 12 client replacements exchanged PTY input and output on the first attempt and kept the original PID. All six attempts to attach while another client still held the terminal returned the busy status and left that client connected.

Tower can reuse a session ID on resume. The dashboard now clears the pending removal when Tower confirms the exit or reserves the ID again, so the resumed row can appear immediately. A tmux pane can also disappear while a multiplexed SSH client keeps running. The attach wrapper now handles the terminal hangup while waiting for that client. A per-window ID ties the report, binding and delayed close to the same opening. [Tower mirror](../../../src/backend/tower_remote.rs) · [Window bindings](../../../src/app/bindings.rs) · [Attach wrapper](../../../src/backend/mod.rs)

The pinned Tower inventory merges app-server and native histories. For daemon-backed Codex, the Miao host daemon queries the app-server from the host's Tower configuration and applies Tower's thread-eligibility check. Both daemons must resolve the same Tower configuration and Codex home. An older Miao server reports that an upgrade is needed to list these Codex threads. [Host inventory](../../../crates/cm-server/src/tower_resume.rs)

One close case needs a stronger guarantee from Tower. If a brand-new attach window closes before Tower publishes its first worker record, Miao keeps the worker alive. A subsequent resume can reuse the Tower ID, and the pinned kill RPC accepts only that ID. A kill operation that also names the worker generation would let Miao safely honor the earlier close. Bindings saved by older Miao versions also lack a per-window ID and rely on terminal snapshots for cleanup. [Window lifecycle](../../remote-sessions.md)

## Warm SSH measurements

Both backends now send the open request about 39 ms after the user confirms the working directory. Before the dashboard change, a validated launch could already be queued when the event loop went to sleep for up to 100 ms. The dashboard now dispatches that launch immediately. [Event loop](../../../src/app/run.rs)

| Warm SSH stage, median ms | Earlier legacy | Earlier Tower | Final legacy | Final Tower |
| --- | ---: | ---: | ---: | ---: |
| Enter to start of open RPC | 70.6 | 138.7 | 39.1 | 38.9 |
| Open RPC round trip | 1.6 | 11.1 | 1.4 | 11.0 |
| RPC reply to attach process creation | 56.0 | 43.0 | 57.6 | 42.7 |
| Attach to supervisor process creation | 10.0 | 20.0 | 10.0 | 20.0 |
| Supervisor creation to agent fixture entry | 75.5 | 58.0 | 70.2 | 58.8 |
| Agent entry to first visible fixture output | 28.6 | 29.2 | 27.0 | 25.4 |
| **Enter to first visible fixture output** | **246.4** | **306.9** | **201.0** | **195.7** |
| Enter to first visible fixture output, p95 | 285.5 | 324.1 | 233.2 | 222.0 |

Each column covers 12 warm opens across two blocks with alternating backend order. We excluded the first open of each seven-session block. “Earlier” is the intermediate build measured during this follow-up. The November 29 baseline used a later readiness observation that also waited for the hook and binding. Here the clock stops at the first tmux snapshot displaying the fixture marker. Process creation times come from the kernel at 10 ms resolution. Each stage is summarized independently. With 12 observations, the nearest-rank p95 is the slowest trial. The final 5.3 ms difference in total medians is small relative to the trial-to-trial spread. [Per-trial measurements](warm-attach.csv)

A proxy on the SSH peer measured a median of 11.2 ms inside the peer and 12.4 ms for the dashboard round trip across six additional warm Tower opens. Adding 100 ms to each Git subprocess started by the Tower daemon moved those medians to 118.2 and 119.6 ms over another six opens. The experiment shows that Git discovery can hold up an ordinary open. Its normal cost depends on the checkout and host. Tower currently awaits optional checkout registration for up to five seconds. Moving that registration off the open path would protect launch latency on slow filesystems. Opens requesting a specific checkout still need to validate its availability before launch. [Pinned Tower checkout handling](https://github.com/hyperlogue/tower/blob/239e6a49b69f27e120e195c69ca083353b74e71b/crates/tower-server/src/worker/vcs.rs#L145-L175)

| Peer backend memory, proportional set size (MiB) | Legacy, two blocks | Tower, two blocks |
| --- | ---: | ---: |
| Before first open | 6.5–6.6 | 19.3 |
| One idle session attached | 9.4–9.5 | 30.6 |
| After last close | 7.4–7.6 | 26.3 |

The memory samples include the peer's Miao and Tower backend processes. SSH, the dashboard and the agent are excluded. In the first idle Tower snapshot the Tower daemon used 14.0 MiB PSS, Miao-server 6.5, the terminal pool 2.8, the attach client 2.9 and the supervisor 4.4. The two blocks measured about 21 MiB more backend memory for one attached Tower session on this host.

## Reproduction

The commit that adds this report contains the measured Miao source (`6937722`), the Tower pin and the follow-up capsule. From that checkout, use the Nix shell and release build commands in the baseline report. Also build the standalone pool client with `cargo build --release --locked --offline -p captain-miao-client`. The commands below replay the acceptance checks and both timing experiments. The timing groups run one guest at a time. [Build instructions](README.md#reproducing-the-study) · [Follow-up capsule](follow-up.tar.gz)

```sh
study_dir=$(mktemp -d)
tar -xzf docs/research/tower-backends/follow-up.tar.gz -C "$study_dir"
for group in core late history flags manual windows client profile peer; do
  python3 "$study_dir/lab/followup.py" "$group" "$study_dir/replay"
done
python3 "$study_dir/lab/check_followup.py" "$study_dir/replay" --csv "$study_dir/warm-attach.csv"
```

The archive contains the Python drivers, successful run-level JSON in `results/`, and the earlier warm SSH profile in `before-dispatch/`. The verifier requires first-attempt PTY output and input, the original PID after the close delay, authoritative flag values and the real Codex thread identities. The CSV records the warm trials individually. [Per-trial measurements](warm-attach.csv)
