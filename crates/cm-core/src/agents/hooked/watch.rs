//! Watching a transcript for changes — the mechanism only.
//!
//! Everything here is about *noticing* a write: which watcher can see it, what
//! an event has to look like to count as ours, and what to do where the platform
//! cannot report one at all. Nothing here reads a transcript or touches a
//! `LauncherState`; folding a read into the row is `launcher.rs`'s job, and the
//! seam between the two is a bare `tx.send(())` — a wake, carrying nothing.
//!
//! Two watchers, because one does not cover the ground: the platform's
//! event-driven one (FSEvents/inotify) wherever it fires, and a stat poll where
//! it cannot (Codex on macOS — see [`AgentKind::transcript_poll_interval`]).
//! [`TranscriptWatch`] is what makes them interchangeable to the caller, and
//! dropping either is what stops it.

use std::path::{Path, PathBuf};

use notify::Watcher as _;

use crate::agent::AgentKind;

/// A live transcript watch. Dropping either variant stops it — the binding's
/// lifetime is the watch's lifetime, which is how the poll's engaged-only
/// lifecycle (the gate at the bottom of the loop) turns it on and off.
pub(super) enum TranscriptWatch {
    /// The platform's event-driven watcher (FSEvents/inotify) — Claude
    /// everywhere, Codex on Linux.
    #[allow(dead_code)] // held for its Drop; never read
    Event(notify::RecommendedWatcher),
    /// The stat poll standing in where the platform events can't fire (Codex
    /// on macOS — see [`AgentKind::transcript_poll_interval`]).
    #[allow(dead_code)]
    Poll(StatPoll),
}

/// Handle to a [`start_stat_poll`] task; aborts the task on drop, mirroring
/// how dropping a notify watcher stops its watch.
pub(super) struct StatPoll(tokio::task::JoinHandle<()>);

impl Drop for StatPoll {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Stat `path` every `interval` and signal `tx` whenever `(size, mtime)` moves
/// — the stand-in transcript watch for a writer that defeats the platform's
/// fs events (Codex holds its rollout fd open for the whole session, which
/// macOS FSEvents reports nothing for until close; `write(2)` updates the stat
/// metadata immediately). The first stat is a silent baseline: what's already
/// on disk is covered by the creation wake the gate fires, not by this task.
///
/// Comparing both size and full-precision mtime detects successive appends
/// even when a filesystem gives them the same timestamp. See
/// `stat_poll_sees_held_fd_appends`.
pub(super) fn start_stat_poll(
    path: PathBuf,
    tx: tokio::sync::mpsc::UnboundedSender<()>,
    interval: std::time::Duration,
) -> StatPoll {
    StatPoll(tokio::spawn(async move {
        // `Some((size, mtime))` per stat; `None` = missing/unreadable. The
        // outer Option distinguishes "no baseline yet" from "file was absent".
        let mut prev: Option<Option<(u64, std::time::SystemTime)>> = None;
        loop {
            let cur = std::fs::metadata(&path)
                .ok()
                .map(|m| (m.len(), m.modified().unwrap_or(std::time::UNIX_EPOCH)));
            if let Some(p) = &prev
                && *p != cur
            {
                let _ = tx.send(());
            }
            prev = Some(cur);
            tokio::time::sleep(interval).await;
        }
    }))
}

/// Watch Grok's `signals.json` (and any later replaced sibling) only when the
/// file already exists. [`start_file_watcher`] would otherwise fall back to the
/// session directory, which also holds `updates.jsonl`.
pub(super) fn arm_replaced_sidecars(
    agent: AgentKind,
    transcript: &Path,
    tx: tokio::sync::mpsc::UnboundedSender<()>,
    dest: &mut Vec<TranscriptWatch>,
) {
    for path in agent.replaced_sidecar_paths(transcript) {
        if !path.is_file() {
            continue;
        }
        match start_file_watcher(&path, tx.clone()) {
            Ok(w) => dest.push(TranscriptWatch::Event(w)),
            Err(e) => tracing::debug!("sidecar watch failed: {e}"),
        }
    }
}

/// Watch a single file and signal `tx` on every non-Access change, via the
/// platform's event-driven watcher (FSEvents/inotify). Used for the transcript
/// (except where the poll stands in — see [`start_stat_poll`]) and the agent's
/// session-status file. Falls back to watching the parent directory (filtering
/// to `path`) when the file doesn't exist yet.
pub(super) fn start_file_watcher(
    path: &Path,
    tx: tokio::sync::mpsc::UnboundedSender<()>,
) -> notify::Result<notify::RecommendedWatcher> {
    let target = path.to_path_buf();
    // Agents can report a transcript through a symlinked session directory.
    // Accept both the registered path and its canonical spelling.
    let real = canonical_watch_target(path).filter(|p| *p != target);
    // A pathless change on a direct file watch can signal atomic replacement.
    // The parent fallback also covers siblings, including Grok's updates.jsonl.
    let file_present = path.is_file();
    let handler = move |res: notify::Result<notify::Event>| {
        let changed = match res {
            // A rescan covers the transcript even when the event names an ancestor.
            Ok(event) if event.need_rescan() => true,
            // Ignore access events so reading the transcript cannot wake us.
            Ok(event) if !matches!(event.kind, notify::EventKind::Access(_)) => {
                (file_present && event.paths.is_empty())
                    || event
                        .paths
                        .iter()
                        .any(|p| p == &target || Some(p) == real.as_ref())
            }
            _ => false,
        };
        if changed {
            let _ = tx.send(());
        }
    };
    let mut w = notify::recommended_watcher(handler)?;

    // Try watching the file directly; fall back to its parent directory if
    // the file doesn't exist yet (notify requires the path to exist on some
    // platforms). Do *not* also watch the parent when the file exists: for
    // Grok that directory holds `updates.jsonl`, the append stream a file
    // watch exists to ignore.
    if w.watch(path, notify::RecursiveMode::NonRecursive).is_err()
        && let Some(parent) = path.parent()
    {
        w.watch(parent, notify::RecursiveMode::NonRecursive)?;
    }
    Ok(w)
}

/// Canonical spelling of the watched path. If the file is missing, resolve
/// its parent and append the filename so the parent watch can see its creation.
fn canonical_watch_target(path: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::fs::canonicalize(path) {
        return Some(p);
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    Some(std::fs::canonicalize(parent).ok()?.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve transcripts in a symlinked directory both before and after the
    /// file exists so the watch filter can compare either spelling.
    #[test]
    fn canonical_watch_target_resolves_symlinked_dirs() {
        let base = std::env::temp_dir().join(format!("cm-watch-target-{}", std::process::id()));
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let existing = link.join("rollout.jsonl");
        std::fs::write(&existing, b"{}\n").unwrap();
        let want = std::fs::canonicalize(&real).unwrap();
        assert_eq!(
            canonical_watch_target(&existing),
            Some(want.join("rollout.jsonl"))
        );

        // Not yet created: resolved via the parent, which does exist.
        let pending = link.join("not-yet.jsonl");
        assert_eq!(
            canonical_watch_target(&pending),
            Some(want.join("not-yet.jsonl"))
        );

        // Neither the file nor its parent exists: nothing to resolve.
        assert_eq!(
            canonical_watch_target(&base.join("gone").join("x.jsonl")),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
