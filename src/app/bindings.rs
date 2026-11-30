//! Client-side window↔session bindings.
//!
//! The dashboard owns the session↔window binding for every session it spawns —
//! local and remote uniformly (§6). Each binding is keyed by
//! `(host, token)`, where the **token** is the session's `pool_session` for a
//! remote pty-pool session (the libshpool join key the local `ssh attach` window
//! names — §8) or its dashboard-minted `launch_id` for a local one. The
//! value is the local window the dashboard opened. When that window dies (laptop
//! slept, ssh dropped, or — locally — the user closed the kitty window) the
//! binding is pruned against the live window set; for a remote session that
//! detaches the row from the dashboard (§5), for a local one it just
//! garbage-collects (the launcher died with its window).
//!
//! Pure data structure: the spawn path calls [`WindowBindings::record`], the
//! reload loop calls [`WindowBindings::prune_dead`] with a `Terminal::snapshot`'s
//! live window ids, and startup seeds it from `window-bindings.json`. See
//! `docs/remote-sessions.md` §6, §8.
//!
//! **Two detectors notice a window is gone, and the binding is retired by
//! whichever gets there first.** [`WindowBindings::prune_dead`] diffs the live
//! window set; [`WindowBindings::prune_token`] answers the attach wrapper's
//! detach report. They are not interchangeable: the snapshot knows only *that*
//! the window went, while the report is the sole witness to *how* — the exit
//! status separating a hand-closed window from a dropped ssh, which is the whole
//! input to `[remote] on_window_close`. So retiring is one-shot but the answer
//! is not: a binding the snapshot took stays answerable for
//! [`PRUNE_REPORT_GRACE`], and the two deliberate paths ([`WindowBindings::record`]
//! and [`WindowBindings::remove`]) revoke that. Reading the answer is the
//! dashboard's job (`App::apply_detach_reports`); all this module promises is
//! that a report always finds something to answer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::state::{DetachReport, HostId};
use crate::terminal::WindowId;

/// Identifies one bound session: its host plus the binding **token** — the pool
/// session name for a remote session (§8) or the `launch_id` for a local one.
/// Only surfaces at the [`WindowBindings::prune_dead`] boundary (the
/// dropped keys); lookups probe the two-level map by reference and never build
/// one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct BindingKey {
    pub(crate) host: HostId,
    pub(crate) token: String,
}

/// A bound window, plus when the dashboard opened it.
struct Bound {
    attach_id: Option<String>,
    window: WindowId,
    /// Feeds [`RetiredBinding::held_for`], which tells an attach that ran and
    /// then ended from one that died on arrival.
    since: Instant,
}

impl Bound {
    /// What a binding becomes the moment it is retired. Stamped here rather than
    /// when the report is read, so the two detectors describe the same window
    /// the same way — and so `held_for` measures the attach, not the latency of
    /// whichever detector happened to notice.
    fn retire(self) -> RetiredBinding {
        RetiredBinding {
            attach_id: self.attach_id,
            window: self.window,
            held_for: self.since.elapsed(),
        }
    }
}

/// What [`WindowBindings::prune_token`] hands back: the window that was bound,
/// and how long it had been. The caller needs the duration to decide whether the
/// window is worth closing or worth leaving on screen, so it is returned rather
/// than the raw `Instant` — the policy is the dashboard's, the bookkeeping is
/// this module's.
pub(crate) struct RetiredBinding {
    attach_id: Option<String>,
    pub(crate) window: WindowId,
    pub(crate) held_for: Duration,
}

/// How long a binding retired by [`WindowBindings::prune_dead`] stays
/// answerable by [`WindowBindings::prune_token`].
///
/// Sized by the race it settles, which is decided by *focus*: closing the last
/// attach window hands focus back to the dashboard, whose `FocusGained` arms the
/// prune on the spot — so its `kitten @ ls` beats the wrapper's
/// `miao attach-exited` and the report arrives to find nothing. Close one of
/// several and focus lands on a sibling window, nothing arms, and the report
/// wins. That is the whole of why a closed window's session used to survive only
/// when it was the last one open.
///
/// Generous on purpose. The report is written milliseconds after the window
/// dies, so anything past a second is already slack for a loaded machine — while
/// on the other side nothing but a real window teardown produces the 129 this
/// gates, and a queued close still waits out
/// [`CLOSE_ON_WINDOW_CLOSE_DELAY`](super::CLOSE_ON_WINDOW_CLOSE_DELAY) with the
/// dashboard alive.
const PRUNE_REPORT_GRACE: Duration = Duration::from_secs(10);

struct Opening {
    id: Weak<str>,
    order: u64,
    report: Option<DetachReport>,
    /// A reservation can return its pool token after a newer attach or detach
    /// for that row. A late spawn completion must respect the newer request.
    superseded: HashSet<BindingKey>,
}

pub(crate) enum SpawnCompletion {
    Bind(Option<DetachReport>),
    Superseded,
}

/// `(host, token) → local window` for every session the dashboard has a window
/// for. Nested `host → (token → window)` so `window_for`/`remove` probe by
/// `&HostId` then `&str` without allocating a [`BindingKey`]. Invariant: an
/// inner map is never left empty — every retirement goes through
/// [`WindowBindings::take`], which drops the host entry when its last token
/// goes, so `is_empty` is just the outer map's emptiness.
#[derive(Default)]
pub(crate) struct WindowBindings {
    by_host: HashMap<HostId, HashMap<String, Bound>>,
    /// The spawn owns the ID until the UI binds its window. A failed or
    /// cancelled spawn drops it and any early report expires with it.
    opening: HashMap<String, Opening>,
    next_order: u64,
    /// Sessions the dashboard **expects** to be holding an attach window for.
    ///
    /// Deliberately outlives the window itself: [`WindowBindings::prune_dead`]
    /// drops the binding when the window dies but leaves this set alone, so
    /// after a laptop sleep or a broken pipe the dashboard still knows *which*
    /// sessions the user had open and can reattach them all on reconnect (§7).
    /// A deliberate `D` detach clears it — that's the whole distinction between
    /// "you detached" and "the link dropped".
    expected: HashSet<BindingKey>,
    /// Bindings [`WindowBindings::prune_dead`] retired in the last
    /// [`PRUNE_REPORT_GRACE`], so a detach report that lost the race to the
    /// snapshot still finds what it came to retire. Kept out of `by_host`
    /// deliberately: for every other purpose — the detached tier, `Enter`,
    /// auto-reattach — the binding really is gone the moment the snapshot says
    /// the window is.
    recently_pruned: HashMap<BindingKey, (RetiredBinding, Instant)>,
}

impl WindowBindings {
    /// Mint the identity before the terminal starts the wrapper. A UUID stays
    /// unique across dashboard restarts and terminal window ID reuse.
    pub(crate) fn begin_attempt(&mut self) -> Arc<str> {
        self.opening
            .retain(|_, opening| opening.id.strong_count() != 0);
        self.next_order += 1;
        let id: Arc<str> = format!("L{}", uuid::Uuid::new_v4()).into();
        self.opening.insert(
            id.to_string(),
            Opening {
                id: Arc::downgrade(&id),
                order: self.next_order,
                report: None,
                superseded: HashSet::new(),
            },
        );
        id
    }

    pub(crate) fn defer_opening_report(&mut self, report: &DetachReport) -> bool {
        let Some(opening) = report
            .attach_id
            .as_deref()
            .and_then(|id| self.opening.get_mut(id))
        else {
            return false;
        };
        if opening.id.strong_count() == 0 {
            return false;
        }
        opening.report.get_or_insert_with(|| report.clone());
        true
    }

    pub(crate) fn finish_attempt(
        &mut self,
        id: &str,
        host: &HostId,
        token: &str,
    ) -> SpawnCompletion {
        let Some(opening) = self.opening.remove(id) else {
            return SpawnCompletion::Bind(None);
        };
        let key = BindingKey {
            host: host.clone(),
            token: token.to_string(),
        };
        if opening.superseded.contains(&key) {
            return SpawnCompletion::Superseded;
        }
        // Two reservations can return the same reusable token. A newer
        // completion claims it even if the previous spawn is still in flight.
        for older in self
            .opening
            .values_mut()
            .filter(|other| other.order < opening.order)
        {
            older.superseded.insert(key.clone());
        }
        SpawnCompletion::Bind(
            opening
                .report
                .filter(|r| r.host == host.0 && r.token == token),
        )
    }

    /// Lift the binding for `(host, token)` out of the live map, dropping the
    /// host entry when that was its last token.
    ///
    /// Every retirement goes through here — the deliberate [`Self::remove`], the
    /// report's [`Self::prune_token`], the snapshot's [`Self::prune_dead`] — so
    /// the "an inner map is never left empty" invariant has one home rather than
    /// three copies to keep in step. What differs between the three is only what
    /// they do with the [`Bound`] and with the two memories beside it
    /// (`expected`, `recently_pruned`); that difference is the whole of their
    /// semantics, and it reads plainly once the bookkeeping is out of the way.
    fn take(&mut self, host: &HostId, token: &str) -> Option<Bound> {
        let inner = self.by_host.get_mut(host)?;
        let taken = inner.remove(token);
        if inner.is_empty() {
            self.by_host.remove(host);
        }
        taken
    }

    /// Record (or replace) the local window bound to a session's token, and
    /// remember that this session is expected to stay attached.
    pub(crate) fn record(
        &mut self,
        host: HostId,
        token: String,
        window: WindowId,
        attach_id: Option<String>,
    ) {
        let key = BindingKey {
            host: host.clone(),
            token: token.clone(),
        };
        // A fresh window for this session settles the race the grace map exists
        // for: whatever the old binding was, a report naming it can no longer
        // mean "end the session behind this row".
        self.recently_pruned.remove(&key);
        self.expected.insert(key);
        self.by_host.entry(host).or_default().insert(
            token,
            Bound {
                attach_id,
                window,
                since: Instant::now(),
            },
        );
    }

    /// Drop the binding for `(host, token)` if present, returning the window it
    /// pointed at. Used by an explicit **detach**: the dashboard closes the local
    /// `ssh attach` window and forgets it, while the remote pool session keeps
    /// running (so the row stays and `Enter` re-attaches). Distinct from
    /// [`WindowBindings::prune_dead`], which reacts to a window that *already*
    /// died; this initiates the teardown — and being deliberate, it also clears
    /// the expected-attached memory so auto-reattach leaves it detached.
    pub(crate) fn remove(&mut self, host: &HostId, token: &str) -> Option<WindowId> {
        let key = BindingKey {
            host: host.clone(),
            token: token.to_string(),
        };
        self.expected.remove(&key);
        self.supersede(&key)
    }

    /// A replacement or explicit detach revokes the old wrapper's ability
    /// to close this session, even if the snapshot already retired its window.
    pub(crate) fn supersede(&mut self, key: &BindingKey) -> Option<WindowId> {
        self.recently_pruned.remove(key);
        self.take(&key.host, &key.token).map(|b| b.window)
    }

    pub(crate) fn supersede_openings(&mut self, host: &HostId, token: &str) {
        self.opening.retain(|_, opening| {
            if opening.id.strong_count() == 0 {
                return false;
            }
            opening.superseded.insert(BindingKey {
                host: host.clone(),
                token: token.to_string(),
            });
            true
        });
    }

    /// Retire the binding for `(host, token)` because a **detach report** says
    /// its window is gone, returning what was bound.
    ///
    /// Keeps [`Self::prune_dead`]'s semantics rather than [`Self::remove`]'s:
    /// the expected-attached memory **survives**. The caller is a report from a
    /// window that ended, which is "the link dropped", not "you detached" — from
    /// here a closed window and a killed ssh are indistinguishable, and both
    /// should come back when the host reconnects. Only `D` retires the
    /// expectation.
    ///
    /// A binding the snapshot already retired is answered from the grace map
    /// instead, once, for [`PRUNE_REPORT_GRACE`] — the module doc says why the
    /// report must not go unanswered merely because it lost that race.
    pub(crate) fn prune_token(
        &mut self,
        host: &HostId,
        token: &str,
        attach_id: &str,
    ) -> Option<RetiredBinding> {
        if self.attach_id_for(host, token) == Some(attach_id) {
            return self.take(host, token).map(Bound::retire);
        }
        let key = BindingKey {
            host: host.clone(),
            token: token.to_string(),
        };
        if self.recently_pruned.get(&key)?.0.attach_id.as_deref() != Some(attach_id) {
            return None;
        }
        let (retired, at) = self.recently_pruned.remove(&key)?;
        (at.elapsed() < PRUNE_REPORT_GRACE).then_some(retired)
    }

    /// Tokens on `host` the dashboard expects to be attached to but currently
    /// holds no window for — the auto-reattach work list after a reconnect (§7).
    pub(crate) fn expected_without_window(&self, host: &HostId) -> Vec<String> {
        self.expected
            .iter()
            .filter(|k| &k.host == host)
            .filter(|k| self.window_for(&k.host, &k.token).is_none())
            .map(|k| k.token.clone())
            .collect()
    }

    /// Forget every expectation for sessions no longer present on their host, so
    /// a killed session isn't reattached forever. `live` is the set of
    /// `(host, token)` pairs the current rows carry.
    pub(crate) fn retain_expected(&mut self, live: &HashSet<BindingKey>) {
        self.expected.retain(|k| live.contains(k));
    }

    pub(crate) fn attach_id_for(&self, host: &HostId, token: &str) -> Option<&str> {
        self.by_host.get(host)?.get(token)?.attach_id.as_deref()
    }

    /// The local window bound to this session's token, if any.
    pub(crate) fn window_for(&self, host: &HostId, token: &str) -> Option<&WindowId> {
        self.by_host.get(host)?.get(token).map(|b| &b.window)
    }

    /// Drop bindings whose window is no longer in `live` (the windows a
    /// `Terminal::snapshot` currently shows). Returns the dropped keys — the
    /// remote sessions that just detached and should leave the dashboard.
    pub(crate) fn prune_dead(&mut self, live: &HashSet<WindowId>) -> Vec<BindingKey> {
        let dead: Vec<BindingKey> =
            self.by_host
                .iter()
                .flat_map(|(host, inner)| {
                    inner.iter().filter(|(_, b)| !live.contains(&b.window)).map(
                        move |(token, _)| BindingKey {
                            host: host.clone(),
                            token: token.clone(),
                        },
                    )
                })
                .collect();
        // Anything already past the grace is dead weight; sweeping on the one
        // path that inserts keeps the map bounded without a timer of its own.
        let now = Instant::now();
        self.recently_pruned
            .retain(|_, (_, at)| now.duration_since(*at) < PRUNE_REPORT_GRACE);
        for k in &dead {
            if let Some(bound) = self.take(&k.host, &k.token) {
                self.recently_pruned
                    .insert(k.clone(), (bound.retire(), now));
            }
        }
        dead
    }

    /// Whether the dashboard holds no window bindings at all (local or remote).
    pub(crate) fn is_empty(&self) -> bool {
        self.by_host.is_empty()
    }

    /// Whether any binding is for a *remote* host — the gate for the reload
    /// loop's detach-prune snapshot. Local `launch_id` bindings (every
    /// dashboard-spawned local session has one) GC via their own state file, so
    /// they must not force a terminal snapshot; only a live remote attachment
    /// needs one to notice its window died.
    pub(crate) fn has_remote(&self) -> bool {
        self.by_host.keys().any(|h| !h.is_local())
    }

    /// Number of bound sessions. Test-only — no production caller today, so it's
    /// gated to test builds rather than carrying an `allow(dead_code)`.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_host.values().map(HashMap::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(s: &str) -> HostId {
        HostId(s.to_string())
    }
    fn win(s: &str) -> WindowId {
        WindowId(s.to_string())
    }

    #[test]
    fn record_then_lookup_is_host_qualified() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "sess".into(), win("w1"), Some("w1".into()));
        b.record(host("h2"), "sess".into(), win("w2"), Some("w2".into()));
        // Same session name on different hosts must not collide.
        assert_eq!(b.window_for(&host("h1"), "sess"), Some(&win("w1")));
        assert_eq!(b.window_for(&host("h2"), "sess"), Some(&win("w2")));
        assert_eq!(b.window_for(&host("h1"), "other"), None);
        assert_eq!(b.len(), 2);
    }

    #[test]
    fn remove_drops_only_the_matching_binding() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "sess".into(), win("w1"), Some("w1".into()));
        b.record(host("h2"), "sess".into(), win("w2"), Some("w2".into()));
        // Removing one host's binding returns its window and leaves the other.
        assert_eq!(b.remove(&host("h1"), "sess"), Some(win("w1")));
        assert_eq!(b.window_for(&host("h1"), "sess"), None);
        assert_eq!(b.window_for(&host("h2"), "sess"), Some(&win("w2")));
        // Removing an absent binding is a no-op returning None.
        assert_eq!(b.remove(&host("h1"), "sess"), None);
    }

    #[test]
    fn record_replaces_window_for_same_session() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "sess".into(), win("w1"), Some("w1".into()));
        b.record(host("h1"), "sess".into(), win("w2"), Some("w2".into()));
        assert_eq!(b.window_for(&host("h1"), "sess"), Some(&win("w2")));
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn prune_dead_drops_and_returns_unbacked_windows() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "live".into(), win("w1"), Some("w1".into()));
        b.record(host("h1"), "dead".into(), win("w2"), Some("w2".into()));
        b.record(host("h2"), "also-dead".into(), win("w3"), Some("w3".into()));

        let live: HashSet<WindowId> = [win("w1")].into_iter().collect();
        let mut dropped = b.prune_dead(&live);
        dropped.sort_by(|a, c| a.token.cmp(&c.token));

        assert_eq!(dropped.len(), 2);
        assert_eq!(dropped[0].token, "also-dead");
        assert_eq!(dropped[1].token, "dead");
        // The live binding survives; the dead ones are gone.
        assert_eq!(b.window_for(&host("h1"), "live"), Some(&win("w1")));
        assert_eq!(b.window_for(&host("h1"), "dead"), None);
        assert!(!b.is_empty() && b.len() == 1);
    }

    /// A binding the snapshot prune retired is still answerable by the report
    /// that follows — once, and never after the deliberate paths have spoken.
    #[test]
    fn a_pruned_binding_answers_one_late_report() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "a".into(), win("w1"), Some("w1".into()));
        b.prune_dead(&HashSet::new());

        assert!(b.prune_token(&host("h1"), "a", "older").is_none());
        let recovered = b
            .prune_token(&host("h1"), "a", "w1")
            .expect("the late report");
        assert_eq!(recovered.window, win("w1"));
        assert!(
            b.prune_token(&host("h1"), "a", "w1").is_none(),
            "and only once — a second report has nothing left to retire"
        );

        // `D` is the ordering the close policy leans on: retire, then close the
        // window. A prune that already retired the binding must not leave a
        // remnant for the 129 that follows.
        b.record(host("h1"), "b".into(), win("w2"), Some("w2".into()));
        b.prune_dead(&HashSet::new());
        b.remove(&host("h1"), "b");
        assert!(
            b.prune_token(&host("h1"), "b", "w2").is_none(),
            "an explicit detach forgets the pruned remnant too"
        );

        // So does re-attaching. Auto-reattach binds a fresh window for a token
        // the prune just retired, and the live binding must be the only thing
        // left to answer for it — a remnant behind it would retire the *new*
        // window on a report about the old one.
        b.record(host("h1"), "c".into(), win("w3"), Some("w3".into()));
        b.prune_dead(&HashSet::new());
        b.record(host("h1"), "c".into(), win("w4"), Some("w4".into()));
        assert!(b.prune_token(&host("h1"), "c", "w3").is_none());
        assert_eq!(
            b.prune_token(&host("h1"), "c", "w4").map(|r| r.window),
            Some(win("w4")),
            "the live binding answers first"
        );
        assert!(
            b.prune_token(&host("h1"), "c", "w4").is_none(),
            "and the re-attach had already cleared the earlier prune's remnant"
        );
    }

    /// The expected-attached memory is what makes auto-reattach possible: a
    /// window dying (sleep / dropped ssh) must NOT be read as "the user wants
    /// this detached", while pressing `D` must.
    #[test]
    fn expectation_survives_a_dead_window_but_not_an_explicit_detach() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "a".into(), win("w1"), Some("w1".into()));
        b.record(host("h1"), "b".into(), win("w2"), Some("w2".into()));
        assert!(b.expected_without_window(&host("h1")).is_empty());

        // Both windows died with the link — both are still expected, so both
        // come back on reconnect.
        b.prune_dead(&HashSet::new());
        let mut pending = b.expected_without_window(&host("h1"));
        pending.sort();
        assert_eq!(pending, vec!["a".to_string(), "b".to_string()]);

        // A deliberate detach of `a` retires the expectation for good.
        b.record(host("h1"), "a".into(), win("w3"), Some("w3".into()));
        b.remove(&host("h1"), "a");
        assert_eq!(
            b.expected_without_window(&host("h1")),
            vec!["b".to_string()]
        );

        // A session that's gone from the host stops being expected at all.
        b.retain_expected(&HashSet::new());
        assert!(b.expected_without_window(&host("h1")).is_empty());
    }

    #[test]
    fn has_remote_only_when_a_non_local_host_is_bound() {
        let mut b = WindowBindings::default();
        // A local `launch_id` binding must not read as a remote attachment —
        // otherwise the reload loop would snapshot the terminal every reload.
        b.record(HostId::local(), "L1-1".into(), win("w1"), Some("w1".into()));
        assert!(!b.has_remote());
        b.record(
            host("remote"),
            "pool-a".into(),
            win("w2"),
            Some("w2".into()),
        );
        assert!(b.has_remote());
        // Dropping the remote binding clears has_remote (its host entry is
        // removed since it was the last token there).
        b.remove(&host("remote"), "pool-a");
        assert!(!b.has_remote());
        assert!(!b.is_empty());
    }

    #[test]
    fn prune_with_all_live_drops_nothing() {
        let mut b = WindowBindings::default();
        b.record(host("h1"), "a".into(), win("w1"), Some("w1".into()));
        b.record(host("h1"), "b".into(), win("w2"), Some("w2".into()));
        let live: HashSet<WindowId> = [win("w1"), win("w2")].into_iter().collect();
        assert!(b.prune_dead(&live).is_empty());
        assert_eq!(b.len(), 2);
    }
}
