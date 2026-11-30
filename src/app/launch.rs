//! Dashboard-owned launches, from an immediate placeholder to a host-owned row.
//!
//! A placeholder has no pid and never enters `App::sessions`. Reservations and
//! window creation run in separate workers; `poll` records the token before it
//! starts a window, so even an immediate attach-exit report can be retained.
//! Host + token is the only reconciliation key. Directory, agent and arrival
//! order cannot distinguish two launches requested in the same directory.
//!
//! The newest placeholder takes the cursor immediately. Enter queues one
//! focus request until both its window and matching session are available;
//! further input cancels that request. Other session actions require real
//! launcher state. Selection and rendering share the same ranked row order.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::agent::AgentKind;
use crate::backend::{LaunchPlan, RemoteBackend};
use crate::state::{HostId, LauncherState};
use crate::terminal::{SpawnCommand, SpawnResult, SpawnSpec, SpawnTarget};

use super::FlagKey;

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);

/// Placement captured at the keystroke, shared by synchronous restart/resume
/// and background new-session launches. Later preference changes cannot move
/// an already requested session to another layout or directory.
pub(super) struct WindowLaunch {
    pub local_token: Arc<str>,
    pub host: HostId,
    pub cwd: String,
    pub home: String,
    pub target: SpawnTarget,
    pub title: String,
}

impl WindowLaunch {
    pub fn prepare(&self, plan: LaunchPlan) -> (String, SpawnSpec) {
        self.prepare_with_wrapper(plan, &crate::config::get().launcher)
    }

    fn prepare_with_wrapper(
        &self,
        plan: LaunchPlan,
        config: &crate::config::LauncherConfig,
    ) -> (String, SpawnSpec) {
        let (token, cwd, command) = match plan {
            LaunchPlan::SpawnLocal { mut argv } => {
                argv.extend(["--launch-id".into(), self.local_token.to_string()]);
                let command = if let Some(wrapper) = config
                    .local_wrapper
                    .as_deref()
                    .filter(|w| !w.trim().is_empty())
                {
                    let mut wrapped =
                        vec!["/usr/bin/env".into(), format!("MIAO_LAUNCHER={}", argv[0])];
                    for name in &config.local_wrapper_passthrough_env {
                        if name != "MIAO_LAUNCHER"
                            && cm_core::config::is_valid_env_name(name)
                            && let Ok(value) = std::env::var(name)
                        {
                            wrapped.push(format!("{name}={value}"));
                        }
                    }
                    wrapped.push(cm_core::paths::expand_home(wrapper, &self.home));
                    wrapped.extend(argv.into_iter().skip(1));
                    SpawnCommand::TerminalExec(wrapped)
                } else {
                    SpawnCommand::Exec(argv)
                };
                (
                    self.local_token.to_string(),
                    cm_core::paths::expand_home(&self.cwd, &self.home),
                    command,
                )
            }
            LaunchPlan::AttachRemote { session_name, argv } => {
                // The local attach window starts at home; the remote cwd is
                // interpreted only by its host. Use the same exit reporting
                // and held-error wrapper as attaching an existing session.
                let exe = crate::backend::reporter_exe();
                let argv = crate::backend::report_on_exit_argv(
                    argv,
                    exe.as_deref(),
                    &self.host.0,
                    &session_name,
                    &self.local_token,
                );
                (session_name, self.home.clone(), SpawnCommand::Exec(argv))
            }
        };
        (
            token,
            SpawnSpec {
                cwd,
                target: self.target.clone(),
                command,
                title: Some(self.title.clone()),
                // The launcher/wrapper holds failures itself. Terminal hold
                // can leave an untracked local shell after an SSH disconnect.
                hold: false,
                take_focus: false,
                stack: true,
            },
        )
    }
}

pub(super) struct Request {
    pub agent: AgentKind,
    pub window: WindowLaunch,
    /// A removed/replaced backend must not open a window from its stale reply.
    /// `None` denotes the direct-local backend, including in isolated tests.
    pub owner: Option<Arc<RemoteBackend>>,
}

type Reply<T> = tokio::sync::oneshot::Receiver<anyhow::Result<T>>;

fn work<T: Send + 'static>(
    future: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Reply<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(future.await);
    });
    rx
}

fn ready<T>(rx: &mut Reply<T>) -> Option<anyhow::Result<T>> {
    match rx.try_recv() {
        Ok(result) => Some(result),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            Some(Err(anyhow::anyhow!("session launch worker stopped")))
        }
    }
}

enum Phase {
    Opening(Reply<LaunchPlan>),
    Spawning(Reply<SpawnResult>),
    Waiting(Instant),
    Failed,
}

pub(super) struct Pending {
    pub request: Request,
    /// Creation time for the same newest-first ordering as a fresh idle row.
    pub created_at: u64,
    token: Option<String>,
    connection_epoch: Option<u64>,
    phase: Phase,
    selected: bool,
    activate: bool,
}

impl Pending {
    fn matches(&self, session: &LauncherState) -> bool {
        session.host == self.request.window.host
            && self
                .token
                .as_deref()
                .is_some_and(|token| session.binding_token() == Some(token))
    }
}

/// Which backend accepted this reservation, and how long it may still confirm.
pub(super) struct UnconfirmedLaunch {
    owner: std::sync::Weak<RemoteBackend>,
    epoch: u64,
    pub expires: Instant,
}

impl UnconfirmedLaunch {
    /// A pool reservation is valid only on the connection that issued it.
    pub fn connected_owner<'a>(
        &self,
        backend: Option<&'a crate::backend::Backend>,
        now: Instant,
    ) -> Option<&'a RemoteBackend> {
        let backend = backend?;
        let crate::backend::Backend::Remote(remote) = backend else {
            return None;
        };
        (now < self.expires
            && backend.conn_state().is_connected()
            && self.owner.ptr_eq(&Arc::downgrade(remote))
            && remote.reconnect_epoch() == self.epoch)
            .then_some(remote)
    }
}

pub(super) struct Finished {
    pub launch_id: Arc<str>,
    pub host: HostId,
    pub token: Option<String>,
    pub result: anyhow::Result<SpawnResult>,
}

#[derive(Default)]
pub(super) struct Progress {
    pub finished: Vec<Finished>,
    pub changed: bool,
}

#[derive(Default)]
pub(super) struct Launches {
    pending: Vec<Pending>,
    /// Enter on a placeholder becomes a normal focus action after confirmation.
    activation: Option<FlagKey>,
}

impl Launches {
    pub fn start(
        &mut self,
        request: Request,
        open: impl Future<Output = anyhow::Result<LaunchPlan>> + Send + 'static,
    ) {
        self.clear_selection();
        self.pending.push(Pending {
            connection_epoch: request.owner.as_ref().map(|owner| owner.reconnect_epoch()),
            request,
            created_at: LauncherState::now(),
            token: None,
            phase: Phase::Opening(work(open)),
            selected: true,
            activate: false,
        });
    }

    /// Tests drive the same worker transitions with held replies and a scripted
    /// terminal. Production supplies the serialized terminal spawn function.
    pub fn poll<F>(
        &mut self,
        can_spawn: impl Fn(&Request) -> bool,
        spawn: impl Fn(SpawnSpec) -> F,
        now: Instant,
    ) -> Progress
    where
        F: Future<Output = anyhow::Result<SpawnResult>> + Send + 'static,
    {
        let mut progress = Progress::default();
        for pending in &mut self.pending {
            let result = match &mut pending.phase {
                Phase::Opening(rx) => match ready(rx) {
                    None => continue,
                    Some(Ok(plan)) if can_spawn(&pending.request) => {
                        let (token, spec) = pending.request.window.prepare(plan);
                        pending.token = Some(token);
                        pending.phase = Phase::Spawning(work(spawn(spec)));
                        progress.changed = true;
                        continue;
                    }
                    Some(Ok(_)) => Err(anyhow::anyhow!("launch host was disconnected or changed")),
                    Some(Err(error)) => Err(error),
                },
                Phase::Spawning(rx) => match ready(rx) {
                    None => continue,
                    Some(Ok(result)) if result.window.is_some() => Ok(result),
                    Some(Ok(_)) => Err(anyhow::anyhow!("terminal did not report a window id")),
                    Some(Err(error)) => Err(error),
                },
                Phase::Waiting(_) | Phase::Failed => continue,
            };
            pending.phase = if result.is_ok() {
                Phase::Waiting(now)
            } else {
                Phase::Failed
            };
            progress.changed = true;
            progress.finished.push(Finished {
                launch_id: pending.request.window.local_token.clone(),
                host: pending.request.window.host.clone(),
                token: pending.token.clone(),
                result,
            });
        }
        self.pending.retain(|p| !matches!(p.phase, Phase::Failed));
        progress
    }

    pub fn visible<'a>(&'a self, sessions: &'a [LauncherState]) -> Vec<&'a Pending> {
        self.pending
            .iter()
            .filter(|p| {
                !matches!(p.phase, Phase::Waiting(_)) || !sessions.iter().any(|s| p.matches(s))
            })
            .collect()
    }

    /// A pushed row can beat the spawn reply. Until its window id is recorded,
    /// retain the placeholder and keep that row out of selection/actions:
    /// Enter would otherwise see a detached session and attach a second time.
    pub fn awaiting_window(&self, session: &LauncherState) -> bool {
        self.pending
            .iter()
            .any(|p| matches!(p.phase, Phase::Spawning(_)) && p.matches(session))
    }

    /// Consume confirmations only after the window result has been recorded.
    /// A row can arrive first; the placeholder stays until its window is bound.
    pub fn reconcile(
        &mut self,
        sessions: &[LauncherState],
        now: Instant,
    ) -> (Option<FlagKey>, Vec<HostId>) {
        let mut focus = None;
        let mut activation = None;
        let mut expired = Vec::new();
        self.pending.retain(|pending| {
            let Phase::Waiting(since) = pending.phase else {
                return true;
            };
            if let Some(session) = sessions.iter().find(|s| pending.matches(s)) {
                if pending.selected {
                    focus = Some(super::flag_key(session));
                    if pending.activate {
                        activation = focus.clone();
                    }
                }
                return false;
            }
            if now.saturating_duration_since(since) >= CONFIRM_TIMEOUT {
                expired.push(pending.request.window.host.clone());
                return false;
            }
            true
        });
        if activation.is_some() {
            self.activation = activation;
        }
        (focus, expired)
    }

    pub fn clear_selection(&mut self) {
        self.cancel_activation();
        for pending in &mut self.pending {
            pending.selected = false;
        }
    }

    pub fn selected(&self) -> Option<&Pending> {
        self.pending.iter().find(|pending| pending.selected)
    }

    pub fn get(&self, id: &str) -> Option<&Pending> {
        self.pending
            .iter()
            .find(|p| p.request.window.local_token.as_ref() == id)
    }

    fn select(&mut self, id: &str) {
        self.clear_selection();
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|p| p.request.window.local_token.as_ref() == id)
        {
            pending.selected = true;
        }
    }

    pub fn cancel_activation(&mut self) {
        self.activation = None;
        for pending in &mut self.pending {
            pending.activate = false;
        }
    }

    pub fn request_activation(&mut self) {
        if let Some(pending) = self.pending.iter_mut().find(|p| p.selected) {
            pending.activate = true;
        }
    }

    pub fn has_activation(&self) -> bool {
        self.activation.is_some()
    }

    /// The bound window closed before its host row confirmed the launch.
    pub fn close_attempt(
        &mut self,
        host: &HostId,
        token: &str,
        attach_id: &str,
    ) -> Option<UnconfirmedLaunch> {
        let i = self.pending.iter().position(|p| {
            p.request.window.local_token.as_ref() == attach_id
                && &p.request.window.host == host
                && p.token.as_deref() == Some(token)
                && matches!(p.phase, Phase::Waiting(_))
        })?;
        let pending = self.pending.remove(i);
        let Phase::Waiting(since) = pending.phase else {
            unreachable!()
        };
        Some(UnconfirmedLaunch {
            owner: Arc::downgrade(pending.request.owner.as_ref()?),
            epoch: pending.connection_epoch?,
            expires: since + CONFIRM_TIMEOUT,
        })
    }

    /// Workers that can still create windows or return their binding.
    #[cfg(test)]
    pub fn working(&self) -> bool {
        self.pending
            .iter()
            .any(|p| matches!(p.phase, Phase::Opening(_) | Phase::Spawning(_)))
    }

    /// Wait through confirmation on quit so the genuine launcher's pid can be
    /// persisted with its window binding. Confirmation has a bounded deadline.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Real-session indices keep existing command and cache semantics; launch IDs
/// give placeholders a stable cursor target without inventing launcher state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TableRow {
    Session(usize),
    Launch(String),
}

impl super::App {
    pub(super) fn ranked_table_rows(&self) -> Vec<TableRow> {
        let pending = self.launches.visible(&self.sessions);
        if pending.is_empty() {
            return (0..self.visible_len()).map(TableRow::Session).collect();
        }
        let mut rows: Vec<_> = self
            .visible_sessions()
            .iter()
            .enumerate()
            .map(|(index, s)| {
                (
                    super::session_sort_key(
                        &s.status,
                        self.flags_of(&super::flag_key(s)),
                        self.is_detached_row(s),
                        s.updated_at,
                        s.active_since,
                    ),
                    TableRow::Session(index),
                )
            })
            .collect();
        rows.extend(pending.into_iter().map(|p| {
            (
                super::session_sort_key(
                    &crate::state::SessionStatus::Starting,
                    super::SessionFlags::default(),
                    false,
                    p.created_at,
                    None,
                ),
                TableRow::Launch(p.request.window.local_token.to_string()),
            )
        }));
        rows.sort_by_key(|(key, _)| *key);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    pub(super) fn selected_table_row(&self) -> Option<TableRow> {
        self.launches
            .selected()
            .map(|p| TableRow::Launch(p.request.window.local_token.to_string()))
            .or_else(|| self.table_state.selected().map(TableRow::Session))
    }

    pub(super) fn select_table_row(&mut self, row: TableRow) {
        match row {
            TableRow::Session(index) => {
                self.launches.clear_selection();
                self.table_state.select(Some(index));
            }
            TableRow::Launch(id) => self.launches.select(&id),
        }
    }

    /// Deliver a queued Enter through the ordinary focus path, once, and only
    /// if the user still points at its session on the focused dashboard.
    pub(super) fn take_launch_focus(&mut self) -> Option<super::Action> {
        let key = self.launches.activation.take()?;
        if self.should_quit
            || !self.focused
            || self.input_mode != super::InputMode::Normal
            || self.session_detail
            || self.selected_key().as_ref() != Some(&key)
        {
            return None;
        }
        self.focus_selected()
    }

    pub(super) fn reconcile_launches(&mut self, now: Instant) -> bool {
        let before = self.launches.pending.len();
        let (focus, expired) = self.launches.reconcile(&self.sessions, now);
        if let Some(key) = focus
            && let Some(index) = self
                .visible_sessions()
                .iter()
                .position(|s| super::matches_key(s, &key))
        {
            self.table_state.select(Some(index));
        }
        for host in expired {
            self.set_status(
                format!(
                    "Session launch on {} has not appeared. Check its window and host connection before retrying.",
                    host.0
                ),
                true,
            );
        }
        before != self.launches.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::SessionStatus;
    use crate::terminal::{TabId, WindowId};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn request(host: &str, local_token: &str) -> Request {
        Request {
            agent: AgentKind::Codex,
            window: WindowLaunch {
                local_token: local_token.into(),
                host: HostId(host.into()),
                cwd: "~/project".into(),
                home: "/work/local".into(),
                target: SpawnTarget::SharedStackTab,
                title: "Codex: project".into(),
            },
            owner: None,
        }
    }

    fn plan(token: &str) -> LaunchPlan {
        LaunchPlan::AttachRemote {
            session_name: token.into(),
            argv: vec!["remote-client".into(), "attach".into(), token.into()],
        }
    }

    fn row(host: &str, token: &str, pid: u32) -> LauncherState {
        let mut row = LauncherState::for_test(AgentKind::Codex, SessionStatus::Starting);
        row.host = HostId(host.into());
        row.launcher_pid = pid;
        row.pool_session = Some(token.into());
        row.cwd = "~/project".into();
        row
    }

    fn window() -> SpawnResult {
        SpawnResult {
            window: Some(WindowId::from(42)),
            tab: Some(TabId::from(7)),
        }
    }

    async fn finish(launches: &mut Launches) -> Vec<Finished> {
        let mut finished = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while launches.working() {
                finished.extend(
                    launches
                        .poll(|_| true, |_| async { Ok(window()) }, Instant::now())
                        .finished,
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("launch workers did not finish");
        finished
    }

    #[tokio::test]
    async fn placeholder_precedes_reservation_and_handoff_handles_an_early_row() {
        let mut launches = Launches::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        launches.start(request("remote", "L1"), async { rx.await.unwrap() });
        assert_eq!(launches.visible(&[]).len(), 1);
        assert!(launches.working());
        assert!(
            launches
                .poll(
                    |_| true,
                    |_| async { panic!("reservation is still pending") },
                    Instant::now()
                )
                .finished
                .is_empty()
        );

        let gate = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(AtomicBool::new(false));
        assert!(tx.send(Ok(plan("pool-a"))).is_ok());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !started.load(Ordering::Relaxed) {
                launches.poll(
                    |_| true,
                    |_| {
                        let gate = gate.clone();
                        let started = started.clone();
                        async move {
                            started.store(true, Ordering::Relaxed);
                            gate.notified().await;
                            Ok(window())
                        }
                    },
                    Instant::now(),
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Same directory, different host/token: neither is this launch.
        let unrelated = [row("other", "pool-a", 1), row("remote", "pool-b", 2)];
        assert_eq!(launches.visible(&unrelated).len(), 1);
        let actual = [row("remote", "pool-a", 3)];
        assert_eq!(launches.visible(&actual).len(), 1);
        assert!(launches.awaiting_window(&actual[0]));
        assert!(launches.reconcile(&actual, Instant::now()).0.is_none());
        assert!(launches.working(), "quit must wait for the window result");

        gate.notify_one();
        let finished = finish(&mut launches).await;
        assert_eq!(finished.len(), 1);
        assert!(!launches.awaiting_window(&actual[0]));
        assert!(launches.visible(&actual).is_empty());
        assert_eq!(finished[0].token.as_deref(), Some("pool-a"));
        assert_eq!(
            finished[0].result.as_ref().unwrap().window,
            Some(WindowId::from(42))
        );
        assert_eq!(
            launches.reconcile(&actual, Instant::now()).0,
            Some((HostId("remote".into()), 3))
        );
        assert!(launches.reconcile(&actual, Instant::now()).0.is_none());
        assert!(!launches.working());
        assert!(launches.is_empty(), "confirmed bindings allow quit");
    }

    #[tokio::test]
    async fn repeated_launches_reconcile_independently_and_only_latest_can_select() {
        let mut launches = Launches::default();
        launches.start(request("remote", "L1"), async { Ok(plan("pool-a")) });
        launches.request_activation();
        launches.start(request("remote", "L2"), async { Ok(plan("pool-b")) });
        launches.request_activation();
        assert_eq!(launches.visible(&[]).len(), 2);
        assert_eq!(finish(&mut launches).await.len(), 2);
        assert!(!launches.working());
        assert!(
            !launches.is_empty(),
            "quit must wait to persist real bindings"
        );
        let first = row("remote", "pool-a", 1);
        assert!(launches.reconcile(&[first], Instant::now()).0.is_none());
        assert!(!launches.has_activation());
        assert_eq!(launches.visible(&[]).len(), 1);
        let second = row("remote", "pool-b", 2);
        assert_eq!(
            launches.reconcile(&[second], Instant::now()).0,
            Some((HostId("remote".into()), 2))
        );
        assert!(launches.visible(&[]).is_empty());
        assert_eq!(launches.activation, Some((HostId("remote".into()), 2)));
    }

    #[tokio::test]
    async fn navigation_and_late_confirmation_never_steal_selection() {
        let mut launches = Launches::default();
        launches.start(request("remote", "L1"), async { Ok(plan("pool-a")) });
        finish(&mut launches).await;
        launches.clear_selection();
        assert!(
            launches
                .reconcile(&[row("remote", "pool-a", 1)], Instant::now())
                .0
                .is_none()
        );

        launches.start(request("remote", "L2"), async { Ok(plan("pool-b")) });
        launches.request_activation();
        finish(&mut launches).await;
        let now = Instant::now();
        assert!(launches.reconcile(&[], now).1.is_empty());
        let (focus, expired) = launches.reconcile(&[], now + CONFIRM_TIMEOUT);
        assert!(focus.is_none());
        assert_eq!(expired, vec![HostId("remote".into())]);
        assert!(launches.visible(&[]).is_empty());
        assert!(launches.is_empty(), "confirmation timeout also allows quit");
        assert!(launches.selected().is_none());
        assert!(!launches.has_activation());
        assert!(
            launches
                .reconcile(&[row("remote", "pool-b", 2)], now + CONFIRM_TIMEOUT)
                .0
                .is_none()
        );
    }

    #[tokio::test]
    async fn only_the_bound_attempt_closes_a_waiting_placeholder() {
        let mut launches = Launches::default();
        launches.start(request("remote", "L1"), async { Ok(plan("pool-a")) });
        let gate = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(AtomicBool::new(false));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !started.load(Ordering::Relaxed) {
                launches.poll(
                    |_| true,
                    |_| {
                        let gate = gate.clone();
                        let started = started.clone();
                        async move {
                            started.store(true, Ordering::Relaxed);
                            gate.notified().await;
                            Ok(window())
                        }
                    },
                    Instant::now(),
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        launches.close_attempt(&HostId("remote".into()), "pool-a", "L1");
        assert!(!launches.is_empty());
        gate.notify_one();
        let finished = finish(&mut launches).await;
        assert_eq!(finished[0].launch_id.as_ref(), "L1");
        launches.close_attempt(&HostId("remote".into()), "pool-a", "older-wrapper");
        assert!(!launches.is_empty());
        launches.close_attempt(&HostId("remote".into()), "pool-a", "L1");
        assert!(launches.visible(&[]).is_empty());
    }

    #[tokio::test]
    async fn failures_and_worker_panics_remove_placeholders_without_retrying() {
        for failure in ["open", "spawn", "missing-id", "panic", "changed-host"] {
            let mut launches = Launches::default();
            launches.start(request("remote", "L1"), async move {
                if failure == "open" {
                    anyhow::bail!("reservation refused");
                }
                if failure == "panic" {
                    panic!("scripted worker failure");
                }
                Ok(plan("pool-a"))
            });
            launches.request_activation();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let finished = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let calls = calls.clone();
                    let result = launches.poll(
                        |_| failure != "changed-host",
                        move |_| {
                            calls.fetch_add(1, Ordering::Relaxed);
                            async move {
                                match failure {
                                    "spawn" => anyhow::bail!("terminal refused"),
                                    "missing-id" => Ok(SpawnResult {
                                        window: None,
                                        tab: None,
                                    }),
                                    _ => panic!("spawn must not run"),
                                }
                            }
                        },
                        Instant::now(),
                    );
                    if !result.finished.is_empty() {
                        break result.finished;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(finished.len(), 1, "{failure}");
            assert!(finished[0].result.is_err(), "{failure}");
            assert!(launches.visible(&[]).is_empty(), "{failure}");
            assert!(launches.selected().is_none(), "{failure}");
            assert!(!launches.has_activation(), "{failure}");
            assert!(!launches.working(), "{failure}");
            assert_eq!(
                calls.load(Ordering::Relaxed),
                usize::from(matches!(failure, "spawn" | "missing-id"))
            );
        }
    }

    #[test]
    fn local_and_pooled_window_plans_preserve_launch_and_attach_contracts() {
        const CHILD: &str = "MIAO_TEST_LOCAL_WRAPPER_ENV";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("app::launch::tests::local_and_pooled_window_plans_preserve_launch_and_attach_contracts")
                .env(CHILD, "1")
                .env("CONTAINER_ID", "dev box='$box'")
                .env("EMPTY_VALUE", "")
                .env("MIAO_LAUNCHER", "stale")
                .env_remove("MISSING_VALUE")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let launch = request("remote", "L1").window;
        let config: crate::config::LauncherConfig = toml::from_str(
            r#"
            local_wrapper = "~/my scripts/enter"
            local_wrapper_passthrough_env = [
                "CONTAINER_ID", "EMPTY_VALUE", "MIAO_LAUNCHER", "not=a=name", "MISSING_VALUE"
            ]
        "#,
        )
        .unwrap();
        let (token, spec) = launch.prepare_with_wrapper(plan("pool-a"), &config);
        assert_eq!(token, "pool-a");
        assert_eq!(spec.cwd, "/work/local");
        assert!(!spec.hold && !spec.take_focus && spec.stack);
        let SpawnCommand::Exec(argv) = spec.command else {
            panic!("expected exec")
        };
        assert_eq!(
            &argv[argv.len() - 3..],
            ["remote-client", "attach", "pool-a"]
        );
        assert!(argv.iter().any(|arg| arg.contains("trap 'stop 129' HUP")));

        let (token, spec) = launch.prepare(LaunchPlan::SpawnLocal {
            argv: vec![
                "miao".into(),
                "launch".into(),
                "codex".into(),
                "~/project".into(),
            ],
        });
        assert_eq!(token, "L1");
        assert_eq!(spec.cwd, "/work/local/project");
        let SpawnCommand::Exec(argv) = spec.command else {
            panic!("expected exec")
        };
        assert_eq!(&argv[argv.len() - 2..], ["--launch-id", "L1"]);

        let plan = LaunchPlan::SpawnLocal {
            argv: vec![
                "/container/bin/miao".into(),
                "launch".into(),
                "codex".into(),
                "/project with spaces".into(),
                "--resume".into(),
                "quoted '$id'".into(),
            ],
        };
        let (_, spec) = launch.prepare_with_wrapper(plan, &config);
        let SpawnCommand::TerminalExec(argv) = spec.command else {
            panic!("expected terminal PATH")
        };
        assert_eq!(
            argv,
            [
                "/usr/bin/env",
                "MIAO_LAUNCHER=/container/bin/miao",
                "CONTAINER_ID=dev box='$box'",
                "EMPTY_VALUE=",
                "/work/local/my scripts/enter",
                "launch",
                "codex",
                "/project with spaces",
                "--resume",
                "quoted '$id'",
                "--launch-id",
                "L1"
            ]
        );
    }
}
