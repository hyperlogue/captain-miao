# Local libshpool extension

Source: the crates.io `libshpool` 0.11.8 package, under Apache-2.0 (`LICENSE`).
The manifest is the registry's normalized manifest; upstream source and its
copyright notices are retained.
One upstream TODO author label is omitted from a comment.

This copy exports `SessionSpool`, which upstream made private in 0.11.8, and
adds the optional `Hooks::session_spool` factory. The daemon passes the
returned spool to its existing PTY output thread. A caller returning `None`
gets the upstream restore behavior.

captain-miao uses the factory to retain terminal modes while discarding screen
contents. The output thread owns the parser, processes detached output, and
sends restoration before subsequent live output. No new socket, sidecar, pool
wire frame, or second PTY relay is involved.

`Hooks::session_input` optionally supplies a `SessionInput` for an attachment's
existing client-to-PTY thread. It can replace input after keybinding handling,
flush a split escape sequence after 30 ms without another byte, and observe the
thread's stop flag during a slow operation. `None` preserves upstream input.
captain-miao uses this for Codex image paste; clipboard policy and encoding stay
outside libshpool. Detach cancels a pending image fetch, and the launcher owns
the attachment files' lifetime across reattachments.

PTY input writes also observe attachment cancellation under backpressure.
The master becomes nonblocking before its relay threads start and stays so
across attachments; its shared output reader handles `EAGAIN` and `EINTR`.
Both direct input and `SessionInput` adapters use a writer that waits for
writability in bounded intervals and checks the stop flag between waits.
Detach can therefore join the old input thread and release the session lock
even while the application is not reading. Pending input from that client is
discarded on cancellation; bytes already accepted by the PTY stay queued.
The existing force-attach retries and wire protocol are unchanged.

When a session's child exits, its output thread returns, as it did in 0.11.7.
Upstream 0.11.8 waits there for the PTY to hang up. The server joins that
thread before dropping the PTY, so a background process still holding the
terminal would keep the thread and its descriptors until it exits.

Patch points: `src/lib.rs`, `src/hooks.rs`, `src/session_restore.rs`,
`src/daemon/server.rs`, and `src/daemon/shell.rs`. Keep the extension confined
to those points when updating the pinned source. The caller and regression
tests live in `crates/cm-server`; the terminal mode parser lives in
`crates/cm-core`.
