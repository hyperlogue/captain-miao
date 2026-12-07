use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{Terminal, backend::TestBackend};

use crate::state::{LauncherState, SessionStatus};
use crate::terminal::{TabId, TabInfo, TabTarget, WindowId};

use super::format::{ansi_to_lines, default_dir_emoji_and_color, format_coarse_age};
use super::{Action, App, Cursor, InputMode};

mod launch_options;
mod resume_options;

// =============================================================================
// Test harness
// =============================================================================

/// Serialises the tests that read `window-bindings.json` back off disk.
///
/// The test runner (`.cargo/test-runner`) gives the whole test *process* one
/// state dir, so every test shares that file while cargo runs them on parallel
/// threads. A test that writes it and then reads it back can otherwise observe
/// another test's projection — which fails in both directions: a missing precondition,
/// or worse, a post-condition that passes because someone else's write happened
/// to omit the token being asserted about.
fn bindings_file_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // Poisoning is irrelevant here — the guard protects a scratch file, and a
    // panicking test has already failed on its own terms.
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct TestDashboard {
    app: App,
    terminal: Terminal<TestBackend>,
}

impl TestDashboard {
    fn new(width: u16, height: u16) -> Self {
        let backend = TestBackend::new(width, height);
        let terminal = Terminal::new(backend).unwrap();
        let mut app = App::new();
        app.home_dir = "/home/test".to_string();
        // Tests run against fabricated paths; treat every path as an existing
        // directory by default so workdir-picker submits aren't rejected.
        // Individual tests override this to exercise the validation/precedence.
        app.dir_exists = |_| true;
        // `App::new` seeds this from `terminal::get()`, which detects the
        // backend from the *test process's* environment — so on a dev machine
        // inside zellij it would come up all-false. Pin the kitty-like
        // default; tests that exercise an unsupported path flip a flag
        // themselves.
        app.capabilities = crate::terminal::Capabilities::default();
        // Graphics tests opt in explicitly; running tests in a real Kitty must
        // not change the default table's geometry or emit image placeholders.
        app.logo.caps = None;
        // `App::new` seeds this from the test process's terminal env (zellij/kitty/
        // none — nondeterministic across machines). Pin it to `None` so the default
        // harness treats every terminal-less mock session/binding as same-terminal
        // (today's behavior); foreign-terminal tests set it explicitly.
        app.terminal_identity = None;
        Self { app, terminal }
    }

    fn show_shortcut_notice(&mut self, dir: &std::path::Path) {
        self.app.dashboard_state = super::dashboard_state::DashboardState::new(
            dir.join("dashboard-overrides.json"),
            env!("CARGO_PKG_VERSION"),
        );
        self.app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(
            super::announcements::ANNOUNCEMENTS
                .iter()
                .filter(|item| item.id == "session-shortcuts-x")
                .collect(),
        );
    }

    fn set_sessions(&mut self, sessions: Vec<LauncherState>) {
        // Mirror the live spawn path: a dashboard-spawned session has a recorded
        // (host, token) → window binding. Seed one for each local session that
        // carries a launch_id + window_id, so `window_id_for_session` resolves in
        // tests as it does live (the launcher no longer self-reports window_id for
        // such sessions). Remote sessions manage their own bindings in-test.
        for s in &sessions {
            if s.host.is_local()
                && let (Some(token), Some(wid)) = (&s.launch_id, &s.window_id)
            {
                self.app.window_bindings.record(
                    crate::state::HostId::local(),
                    token.clone(),
                    wid.clone(),
                    Some("attempt".into()),
                );
            }
        }
        self.app.sessions = sessions;
        // Invalidate like `reload_sessions` does, and for the same reason: the
        // visible order is a cached list of *indices into `sessions`*, so
        // replacing that Vec without bumping the version leaves a projection of
        // the previous rows looking current — which reads as the old order and
        // panics outright once the row count drops. A harness that skipped this
        // is why the live `reload_sessions` ordering bug had no failing test.
        self.app.mark_dirty(Cursor::HoldIndex);
        let len = self.app.visible_sessions().len();
        if len > 0 && self.app.table_state.selected().is_none() {
            self.app.table_state.select(Some(0));
        }
    }

    fn render(&mut self) -> String {
        self.terminal.draw(|f| self.app.draw(f)).unwrap();
        buffer_to_string(self.terminal.backend().buffer())
    }

    fn press(&mut self, code: KeyCode) -> Option<Action> {
        self.app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// `Space t <key>`: preview, detail, the session record, and keep-awake.
    fn press_toggle(&mut self, key: char) -> Option<Action> {
        self.press(KeyCode::Char(' '));
        self.press(KeyCode::Char('t'));
        self.press(KeyCode::Char(key))
    }

    fn press_ctrl(&mut self, code: KeyCode) -> Option<Action> {
        self.app
            .handle_key(KeyEvent::new(code, KeyModifiers::CONTROL))
    }

    /// Dispatch a left-button-down at a screen cell. Two calls at the same cell
    /// in quick succession (well under the 500ms threshold in a test) register
    /// as a double-click.
    fn click(&mut self, column: u16, row: u16) -> Option<Action> {
        self.app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn selected(&self) -> Option<usize> {
        self.app.table_state.selected()
    }
}

fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
    let mut output = String::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            line.push_str(buf[(x, y)].symbol());
        }
        output.push_str(line.trim_end());
        output.push('\n');
    }
    output
}

/// Position of an **ASCII** needle in the rendered buffer, scanning cell by
/// cell rather than over `buffer_to_string` so the caller gets coordinates it
/// can ask for a style at. Cell-wise because a wide glyph earlier in the row
/// makes a byte offset into the flattened line meaningless.
fn find_cell(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
    let bytes = needle.as_bytes();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width.saturating_sub(bytes.len() as u16) {
            if bytes
                .iter()
                .enumerate()
                .all(|(i, b)| buf[(x + i as u16, y)].symbol().as_bytes() == [*b])
            {
                return Some((x, y));
            }
        }
    }
    None
}

// =============================================================================
// Mock builders
// =============================================================================

fn session(pid: u32, cwd: &str, status: SessionStatus) -> LauncherState {
    LauncherState {
        launcher_pid: pid,
        session_id: Some(format!("sess-{pid}")),
        window_id: Some(WindowId::from(pid as u64 * 100)),
        tab_id: Some(TabId::from(pid as u64)),
        cwd: cwd.to_string(),
        updated_at: LauncherState::now(),
        // A dashboard-spawned local session: it carries a launch_id and the
        // dashboard holds the matching (local, launch_id) → window binding.
        // `set_sessions` seeds that binding from `window_id`, so resolution works
        // in tests exactly as it does live. A few tests clear this to exercise the
        // hand-launched fallback (no launch_id, self-reported window_id).
        launch_id: Some(format!("launch-{pid}")),
        ..LauncherState::for_test(crate::agent::AgentKind::Claude, status)
    }
}

fn session_with_tool(pid: u32, cwd: &str, tool: &str) -> LauncherState {
    let mut s = session(pid, cwd, SessionStatus::Active);
    s.last_tool = Some(tool.to_string());
    s
}

fn session_with_prompt(pid: u32, cwd: &str, status: SessionStatus, prompt: &str) -> LauncherState {
    let mut s = session(pid, cwd, status);
    s.last_prompt = Some(prompt.to_string());
    s
}

/// A hosts-editor row carrying only the two fields these tests set; every other
/// field is `Default` at all seven call sites. A blank `target` is what the
/// editor holds for a half-typed entry, so the label-only cases pass `""`
/// rather than needing a second constructor.
fn host_row(label: &str, target: &str) -> super::HostRow {
    super::HostRow {
        label: super::picker::TextInput::with_text(label),
        target: super::picker::TextInput::with_text(target),
        ..Default::default()
    }
}

// =============================================================================
// Rendering the table, and moving in it
// =============================================================================

fn pending_launch(app: &mut App, token: &str) {
    app.launches.start(
        super::launch::Request {
            agent: crate::agent::AgentKind::Codex,
            window: super::launch::WindowLaunch {
                local_token: token.into(),
                host: crate::state::HostId::local(),
                cwd: "/work/new-project".into(),
                home: "/work".into(),
                target: crate::terminal::SpawnTarget::SharedStackTab,
                title: "Codex: new-project".into(),
            },
            owner: None,
        },
        std::future::pending(),
    );
}

#[tokio::test]
async fn pending_launch_ranks_after_follow_up_before_and_after_confirmation() {
    let mut d = TestDashboard::new(120, 24);
    d.app.panels_initialized = true;
    d.app.preview_visible = false;
    d.app.detail_visible = false;
    let mut follow_up = session(1, "/work/follow-up", SessionStatus::Idle);
    follow_up.name = Some("needs-follow-up".into());
    let mut older = session(2, "/work/older", SessionStatus::Idle);
    older.name = Some("older-session".into());
    older.updated_at = LauncherState::now().saturating_sub(60);
    d.app
        .flags
        .entry(super::flag_key(&follow_up))
        .or_default()
        .follow_up = true;
    d.set_sessions(vec![follow_up.clone(), older.clone()]);
    pending_launch(&mut d.app, "pending");

    d.render();
    let buffer = d.terminal.backend().buffer();
    let follow_y = find_cell(buffer, "needs-follow-up").unwrap().1;
    let new_y = find_cell(buffer, "new-session").unwrap().1;
    let older_y = find_cell(buffer, "older-session").unwrap().1;
    assert_eq!(
        new_y,
        follow_y + 1,
        "a pending launch must follow the attention row"
    );
    assert_eq!(older_y, new_y + 1);

    d.app.launches = Default::default();
    for status in [SessionStatus::Starting, SessionStatus::Idle] {
        let mut confirmed = session(3, "/work/new-project", status);
        confirmed.name = Some("new-session".into());
        d.set_sessions(vec![follow_up.clone(), confirmed, older.clone()]);
        d.render();
        assert_eq!(
            find_cell(d.terminal.backend().buffer(), "new-session")
                .unwrap()
                .1,
            new_y
        );
    }
}

#[tokio::test]
async fn ranked_pending_launches_preserve_selection_and_scrolled_mouse_targets() {
    use super::launch::TableRow;
    for width in [78, 120] {
        let mut d = TestDashboard::new(width, 24);
        d.app.panels_initialized = true;
        d.app.preview_visible = false;
        d.app.detail_visible = false;
        let sessions = (1..=30)
            .map(|pid| {
                let mut row = session(pid, &format!("/work/project-{pid}"), SessionStatus::Idle);
                row.updated_at = LauncherState::now().saturating_sub(60);
                if pid <= 10 {
                    d.app
                        .flags
                        .entry(super::flag_key(&row))
                        .or_default()
                        .follow_up = true;
                }
                row
            })
            .collect();
        d.set_sessions(sessions);
        d.app.table_state.select(Some(20));
        let selected = d.app.selected_session().unwrap().launcher_pid;
        for i in 0..4 {
            pending_launch(&mut d.app, &format!("pending-{i}"));
        }
        assert_eq!(
            d.app.selected_table_row(),
            Some(TableRow::Launch("pending-3".into()))
        );
        d.app.select_table_row(TableRow::Session(20));

        // The reservation never resolves. All four launches rank between the
        // attention rows and the older idle rows, within a scrolled viewport.
        let rendered = d.render();
        assert!(rendered.contains("4 starting"), "{rendered}");
        assert_eq!(rendered.matches("new-session").count(), 4, "{rendered}");
        assert_eq!(d.app.sessions.len(), 30);
        assert_eq!(d.app.visible_sessions().len(), 30);
        assert_eq!(d.app.selected_session().unwrap().launcher_pid, selected);
        assert_eq!(
            &d.app.table_rows[10..14],
            &(0..4)
                .map(|i| TableRow::Launch(format!("pending-{i}")))
                .collect::<Vec<_>>()
        );
        let offset = d.app.table_state.offset();
        assert!(offset > 0);
        d.render();
        assert_eq!(
            d.app.table_state.offset(),
            offset,
            "redrawing must not scroll"
        );

        let rect = d.app.last_table_rect.unwrap();
        let targets: Vec<_> = (rect.y + 2..rect.bottom())
            .map(|y| {
                let index = offset + usize::from(y - rect.y - 2);
                (y, d.app.table_rows.get(index).cloned())
            })
            .collect();
        for (y, target) in targets {
            assert_eq!(d.app.table_row_at(y, rect), target);
            let before = d.app.selected_table_row();
            d.click(rect.x + 2, y);
            assert_eq!(d.app.selected_table_row(), target.or(before));
        }

        // Keyboard navigation follows the same order, including placeholders.
        d.app.select_table_row(TableRow::Session(9));
        for i in 0..4 {
            d.press(KeyCode::Down);
            assert_eq!(
                d.app.selected_table_row(),
                Some(TableRow::Launch(format!("pending-{i}")))
            );
        }
        d.press(KeyCode::Down);
        assert_eq!(d.selected(), Some(10));
        d.render();
        let visual_index = d
            .app
            .table_rows
            .iter()
            .position(|row| *row == TableRow::Session(10))
            .unwrap();
        let y = rect.y + 2 + (visual_index - d.app.table_state.offset()) as u16;
        let symbol = crate::config::get()
            .colors
            .ui
            .selection_symbol
            .chars()
            .next()
            .unwrap()
            .to_string();
        assert_eq!(d.terminal.backend().buffer()[(rect.x, y)].symbol(), symbol);
        d.press(KeyCode::Up);
        assert_eq!(
            d.app.selected_table_row(),
            Some(TableRow::Launch("pending-3".into()))
        );

        // Removal returns to the ordinary scroll/click mapping immediately.
        d.app.launches = Default::default();
        assert!(!d.render().contains("4 starting"));
        assert_eq!(
            d.app.table_rows,
            (0..30).map(TableRow::Session).collect::<Vec<_>>()
        );
        assert_eq!(
            d.app.table_row_at(rect.y + 2, rect),
            Some(TableRow::Session(d.app.table_state.offset()))
        );
    }
}

#[tokio::test]
async fn pending_launch_on_empty_and_resized_dashboards_never_becomes_a_session() {
    for (width, height) in [(78, 24), (120, 24), (78, 8), (120, 12)] {
        let mut d = TestDashboard::new(width, height);
        d.app.preview_visible = false;
        pending_launch(&mut d.app, "pending");
        let rendered = d.render();
        assert!(rendered.contains("1 starting"), "{rendered}");
        assert!(d.app.sessions.is_empty());
        assert!(d.app.selected_session().is_none());
        assert!(d.press(KeyCode::Enter).is_none());
        if d.app.last_table_rect.unwrap().height > 2 {
            assert!(rendered.contains("Starting"), "{rendered}");
        }
    }
}

#[tokio::test]
async fn pending_enter_waits_for_confirmation_and_respects_later_input() {
    use super::launch::{Request, TableRow, WindowLaunch};
    use crate::backend::LaunchPlan;
    use crate::state::HostId;
    use crate::terminal::{SpawnResult, SpawnTarget};
    use std::time::{Duration, Instant};

    for next in [
        "focus",
        "double-click",
        "ctrl-digit",
        "no-enter",
        "navigate",
        "escape",
        "quit",
        "focus-lost",
        "ready-navigate",
    ] {
        let mut d = TestDashboard::new(120, 24);
        d.app.panels_initialized = true;
        d.app.preview_visible = false;
        d.app.detail_visible = false;
        let mut first = session(1, "/work/project", SessionStatus::Idle);
        first.name = Some("follow-up".into());
        d.app
            .flags
            .entry(super::flag_key(&first))
            .or_default()
            .follow_up = true;
        d.set_sessions(vec![first.clone()]);
        let host = HostId("remote".into());
        let (tx, rx) = tokio::sync::oneshot::channel();
        d.app.launches.start(
            Request {
                agent: crate::agent::AgentKind::Codex,
                window: WindowLaunch {
                    local_token: "new-launch".into(),
                    host: host.clone(),
                    cwd: "/work/project".into(),
                    home: "/work".into(),
                    target: SpawnTarget::NewTab,
                    title: "Codex: project".into(),
                },
                owner: None,
            },
            async { rx.await.unwrap() },
        );

        assert_eq!(
            d.app.selected_table_row(),
            Some(TableRow::Launch("new-launch".into()))
        );
        assert!(
            d.app.selected_session().is_none(),
            "actions must not target the old row"
        );
        for key in ['X', 'D', 'f', 'p', 'i'] {
            assert!(
                d.press(KeyCode::Char(key)).is_none(),
                "pending row action {key}"
            );
        }
        assert!(d.app.flags_of(&super::flag_key(&first)).follow_up);
        assert!(!d.app.flags_of(&super::flag_key(&first)).pinned);
        d.render();
        let y = find_cell(d.terminal.backend().buffer(), "new-session")
            .unwrap()
            .1;
        assert_eq!(
            y,
            find_cell(d.terminal.backend().buffer(), "follow-up")
                .unwrap()
                .1
                + 1
        );
        let x = d.app.last_table_rect.unwrap().x;
        assert_eq!(
            d.terminal.backend().buffer()[(x, y)].symbol(),
            crate::config::get()
                .colors
                .ui
                .selection_symbol
                .chars()
                .next()
                .unwrap()
                .to_string()
        );
        // Repeating o while pending retains its host, directory, and agent.
        assert!(
            matches!(d.press(KeyCode::Char('o')), Some(Action::NewSessionSplit { host: h, cwd, agent, .. })
            if h == host && cwd == "/work/project" && agent == crate::agent::AgentKind::Codex)
        );
        d.press(KeyCode::Char('O'));
        assert_eq!(workdir_highlighted(&d.app), "/work/project");
        assert!(matches!(&d.app.picker.as_ref().unwrap().kind,
            super::PickerKind::Workdir { host: h, agent: crate::agent::AgentKind::Codex, .. }
            if h == &host));
        d.press(KeyCode::Esc);
        match next {
            "no-enter" => {}
            "double-click" => {
                assert!(d.click(x + 2, y).is_none());
                assert!(d.click(x + 2, y).is_none());
            }
            "ctrl-digit" => {
                assert!(d.press_ctrl(KeyCode::Char('2')).is_none());
            }
            _ => {
                for _ in 0..3 {
                    assert!(d.press(KeyCode::Enter).is_none());
                }
            }
        }
        assert!(
            d.app.take_launch_focus().is_none(),
            "reservation is still held"
        );
        assert!(
            tx.send(Ok(LaunchPlan::AttachRemote {
                session_name: "pool-new".into(),
                argv: vec!["remote-client".into()],
            }))
            .is_ok()
        );

        let spawn_calls = std::cell::Cell::new(0);
        tokio::time::timeout(Duration::from_secs(2), async {
            while d.app.launches.working() {
                let progress = d.app.launches.poll(
                    |_| true,
                    |_| {
                        spawn_calls.set(spawn_calls.get() + 1);
                        async {
                            Ok(SpawnResult {
                                window: Some(WindowId::from(42)),
                                tab: None,
                            })
                        }
                    },
                    Instant::now(),
                );
                for finished in progress.finished {
                    d.app.record_window_binding(
                        finished.host,
                        finished.token.unwrap(),
                        finished.result.unwrap().window.unwrap(),
                        "attempt",
                    );
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            spawn_calls.get(),
            1,
            "repeated Enter must not spawn or attach twice"
        );
        assert!(!d.app.reconcile_launches(Instant::now()));
        assert!(
            d.app.take_launch_focus().is_none(),
            "window alone is not confirmation"
        );

        // Same host and cwd are insufficient: wait for the matching token.
        let mut confirmed = session(2, "/work/project", SessionStatus::Starting);
        confirmed.host = host;
        confirmed.window_id = None;
        confirmed.pool_session = Some("pool-other".into());
        d.set_sessions(vec![first.clone(), confirmed.clone()]);
        assert!(!d.app.reconcile_launches(Instant::now()));
        assert!(d.app.take_launch_focus().is_none());
        match next {
            "navigate" => {
                d.press(KeyCode::Up);
            }
            "escape" => {
                d.press(KeyCode::Esc);
            }
            "quit" => {
                d.press(KeyCode::Char('q'));
            }
            "focus-lost" => {
                d.app.focused = false;
            }
            _ => {}
        }
        confirmed.pool_session = Some("pool-new".into());
        d.set_sessions(vec![first, confirmed]);
        assert!(d.app.reconcile_launches(Instant::now()));
        if next == "ready-navigate" {
            d.press(KeyCode::Up);
        }
        let expected_pid = if matches!(next, "navigate" | "ready-navigate") {
            1
        } else {
            2
        };
        assert_eq!(d.app.selected_pid(), Some(expected_pid), "{next}");
        let action = d.app.take_launch_focus();
        if matches!(next, "focus" | "double-click" | "ctrl-digit") {
            assert!(matches!(action, Some(Action::FocusWindow(w)) if w == WindowId::from(42)));
        } else {
            assert!(action.is_none(), "{next}: must not switch windows");
        }
        assert!(
            d.app.take_launch_focus().is_none(),
            "deferred focus is consumed once"
        );
    }
}

#[tokio::test]
async fn pending_and_confirmed_rows_use_identical_session_styling() {
    use crate::agent::AgentKind;
    use crate::state::HostId;

    for width in [78, 120] {
        for host in [HostId::local(), HostId("remote".into())] {
            for searching in [false, true] {
                let mut d = TestDashboard::new(width, 24);
                d.app.panels_initialized = true;
                d.app.preview_visible = false;
                d.app.detail_visible = false;
                if searching {
                    d.app.input_mode = InputMode::Search;
                }
                d.app.host_icons.insert(host.clone(), "⭐".into());
                let cwd = "/work/new-project";
                d.app.launches.start(
                    super::launch::Request {
                        agent: AgentKind::Codex,
                        window: super::launch::WindowLaunch {
                            local_token: "pending".into(),
                            host: host.clone(),
                            cwd: cwd.into(),
                            home: "/work".into(),
                            target: crate::terminal::SpawnTarget::SharedStackTab,
                            title: "Codex: new-project".into(),
                        },
                        owner: None,
                    },
                    std::future::pending(),
                );
                d.app.launches.clear_selection();
                let rendered = d.render();
                assert!(!rendered.contains(cwd), "a cwd is not a last prompt");
                let y = d.app.last_table_rect.unwrap().y + 2;
                let pending: Vec<_> = (0..width)
                    .map(|x| d.terminal.backend().buffer()[(x, y)].clone())
                    .collect();

                d.app.launches = Default::default();
                let mut confirmed = session(42, cwd, SessionStatus::Starting);
                confirmed.agent = AgentKind::Codex;
                confirmed.host = host.clone();
                confirmed.name = Some("new-session".into());
                d.app.record_window_binding(
                    host.clone(),
                    "launch-42".into(),
                    WindowId::from(4200),
                    "attempt",
                );
                d.set_sessions(vec![confirmed]);
                // Neither row is selected: compare session presentation
                // independently of the cursor highlight.
                d.app.table_state.select(None);
                d.render();
                let y = d.app.last_table_rect.unwrap().y + 2;
                for x in 0..width {
                    let before = &pending[x as usize];
                    let after = &d.terminal.backend().buffer()[(x, y)];
                    assert_eq!(
                        before.symbol(),
                        after.symbol(),
                        "cell {x}, width {width}, host {host}"
                    );
                    if !before.symbol().trim().is_empty() {
                        assert_eq!(
                            before.style(),
                            after.style(),
                            "cell {x}, width {width}, host {host}"
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn enter_on_an_early_session_waits_for_its_window_without_attaching_twice() {
    use crate::backend::LaunchPlan;
    use crate::state::HostId;
    use crate::terminal::SpawnResult;
    use std::time::{Duration, Instant};

    let mut d = TestDashboard::new(120, 24);
    let request = super::launch::Request {
        agent: crate::agent::AgentKind::Codex,
        window: super::launch::WindowLaunch {
            local_token: "new-launch".into(),
            host: HostId::local(),
            cwd: "/work/new-project".into(),
            home: "/work".into(),
            target: crate::terminal::SpawnTarget::NewTab,
            title: "Codex: new-project".into(),
        },
        owner: None,
    };
    d.app.launches.start(request, async {
        Ok(LaunchPlan::SpawnLocal {
            argv: vec!["miao".into()],
        })
    });
    tokio::task::yield_now().await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let progress = d.app.launches.poll(
        |_| true,
        |_| {
            let gate = gate.clone();
            async move {
                gate.notified().await;
                Ok(SpawnResult {
                    window: Some(WindowId::from(42)),
                    tab: None,
                })
            }
        },
        Instant::now(),
    );
    assert!(progress.changed);
    let mut early = session(42, "/work/new-project", SessionStatus::Starting);
    early.launch_id = Some("new-launch".into());
    early.window_id = None;
    d.set_sessions(vec![early]);
    assert!(d.render().contains("1 starting"));
    assert!(d.app.visible_sessions().is_empty());
    assert!(
        d.press(KeyCode::Enter).is_none(),
        "must not attach a second window"
    );

    gate.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let progress = d.app.launches.poll(
                |_| true,
                |_| async { panic!("window was already requested") },
                Instant::now(),
            );
            if let Some(finished) = progress.finished.into_iter().next() {
                break finished;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    d.app.record_window_binding(
        finished.host,
        finished.token.unwrap(),
        finished.result.unwrap().window.unwrap(),
        "attempt",
    );
    assert!(d.app.reconcile_launches(Instant::now()));
    assert_eq!(d.app.visible_sessions().len(), 1);
    assert!(!d.render().contains("1 starting"));
    assert_eq!(d.app.selected_pid(), Some(42));
    assert!(
        matches!(d.app.take_launch_focus(), Some(Action::FocusWindow(w)) if w == WindowId::from(42))
    );
    assert!(
        d.app.take_launch_focus().is_none(),
        "queued Enter is delivered only once"
    );
    assert!(
        matches!(d.press(KeyCode::Enter), Some(Action::FocusWindow(w)) if w == WindowId::from(42))
    );
}

#[test]
fn auto_title_from_first_prompt_is_truncated() {
    use super::format::session_display_name;
    use crate::agent::SessionIndex;
    use std::collections::HashMap;
    use unicode_width::UnicodeWidthStr;

    let index = SessionIndex::default();
    let names = HashMap::new();

    let mut s = session(1, "/tmp", SessionStatus::Idle);

    // A short first prompt with no rename passes through unchanged.
    s.first_prompt = Some("fix the flaky test".into());
    assert_eq!(
        session_display_name(&s, &index, &names),
        "fix the flaky test"
    );

    // A long, multi-line opener is flattened to one line and clipped to the
    // auto-title budget (60 cells) with a trailing ellipsis.
    s.first_prompt = Some(
        "please refactor the launcher\nso the transcript and session-file watchers share a channel"
            .into(),
    );
    let title = session_display_name(&s, &index, &names);
    assert!(
        title.width() <= 60,
        "got width {} for {title:?}",
        title.width()
    );
    assert!(title.ends_with('…'));
    assert!(!title.contains('\n'));

    // A deliberate rename is a title by intent — returned in full even when it
    // exceeds the auto-title budget.
    let rename = "the user typed this deliberately long session name out in full themselves";
    assert!(rename.chars().count() > 60);
    s.name = Some(rename.into());
    assert_eq!(session_display_name(&s, &index, &names), rename);
}

#[test]
fn empty_dashboard() {
    let mut d = TestDashboard::new(120, 20);
    let out = d.render();
    assert!(out.contains("captain-miao"), "should show title");
    assert!(out.contains("0 sessions"), "should show zero count");
    assert!(out.contains("Enter"), "should show keybindings");
}

#[test]
fn shows_tool_name_when_active() {
    let mut d = TestDashboard::new(120, 10);
    d.set_sessions(vec![session_with_tool(1, "/home/test/proj", "Bash")]);
    let out = d.render();
    assert!(out.contains("Bash"));
}

#[test]
fn shows_all_status_variants() {
    let mut d = TestDashboard::new(130, 18);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Starting),
        session(2, "/home/test/b", SessionStatus::Active),
        session(3, "/home/test/c", SessionStatus::Compacting),
        session(4, "/home/test/d", SessionStatus::Idle),
        session(5, "/home/test/f", SessionStatus::WaitingForApproval),
        session(6, "/home/test/g", SessionStatus::WaitingForDecision),
        session(7, "/home/test/h", SessionStatus::BackgroundActive),
        session(8, "/home/test/i", SessionStatus::Idle),
        session(9, "/home/test/j", SessionStatus::FailedToStart),
        session(10, "/home/test/k", SessionStatus::Unknown),
    ]);
    let out = d.render();
    assert!(out.contains("10 sessions"));
    assert!(out.contains("Unknown"));
    assert!(out.contains("Starting"));
    assert!(out.contains("Active"));
    assert!(out.contains("Compacting"));
    assert!(out.contains("Idle"));
    assert!(out.contains("Approval"));
    assert!(out.contains("Decision"));
    assert!(out.contains("Task"));
    assert!(!out.contains("Server"));
    assert!(!out.contains("Review"));
    assert!(out.contains("Failed"));
}

#[test]
fn navigation_clamps_at_ends() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(2, "/home/test/b", SessionStatus::Active),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);

    assert_eq!(d.selected(), Some(0));
    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(1));
    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(2));
    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(2), "j at the last row is a no-op");

    d.press(KeyCode::Char('k'));
    assert_eq!(d.selected(), Some(1));
    d.press(KeyCode::Char('k'));
    assert_eq!(d.selected(), Some(0));
    d.press(KeyCode::Char('k'));
    assert_eq!(d.selected(), Some(0), "k at the first row is a no-op");
}

#[test]
fn enter_returns_focus_action() {
    let mut d = TestDashboard::new(120, 10);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let action = d.press(KeyCode::Enter);
    // window_id = pid * 100 = 100
    assert!(matches!(action, Some(Action::FocusWindow(w)) if w == WindowId::from(100)));
}

// =============================================================================
// Mouse input and what Enter dispatches
// =============================================================================

#[test]
fn click_selects_correct_row_when_scrolled() {
    // Regression for CROSS-1: the click→row mapping must add the TableState
    // scroll offset, or every click on a scrolled table lands `offset` rows too
    // high (row 0 no matter where you click).
    let mut d = TestDashboard::new(120, 24);
    let sessions: Vec<_> = (1..=40)
        .map(|pid| session(pid, &format!("/home/test/p{pid}"), SessionStatus::Idle))
        .collect();
    d.set_sessions(sessions);
    // Selecting a row near the bottom makes ratatui scroll the table (non-zero
    // offset) to keep it visible; the offset is written during render.
    d.app.table_state.select(Some(39));
    d.render();

    let rect = d.app.last_table_rect.expect("table rect set on render");
    let offset = d.app.table_state.offset();
    assert!(
        offset > 0,
        "selecting the last row should have scrolled the table"
    );
    let visible_rows = rect.height.saturating_sub(3);
    assert!(
        visible_rows >= 2,
        "test needs at least two visible data rows"
    );

    // Click the second data row: top border (1) + header (1) chrome, then one
    // more. With the offset applied this must resolve to `offset + 1`, not `1`.
    let action = d.click(rect.x + 1, rect.y + 3);
    assert!(action.is_none(), "a single click only selects");
    assert_eq!(d.app.table_state.selected(), Some(offset + 1));
}

#[test]
fn double_click_focuses_local_row_like_enter() {
    // The second click of a double-click routes through the shared focus body,
    // so a local row focuses its window exactly as Enter does.
    let mut d = TestDashboard::new(120, 10);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.render();
    let rect = d.app.last_table_rect.expect("table rect set on render");
    let (col, row) = (rect.x + 1, rect.y + 2);

    assert!(d.click(col, row).is_none(), "first click only selects");
    // window_id = pid * 100 = 100, matching enter_returns_focus_action.
    match d.click(col, row) {
        Some(Action::FocusWindow(w)) => assert_eq!(w, WindowId::from(100)),
        other => panic!("expected FocusWindow(100), got {other:?}"),
    }
}

#[test]
fn double_click_attaches_running_remote_like_enter() {
    // CROSS-6/STATE-9: a double-click on an unattached running remote row now
    // attaches over ssh (like Enter), instead of silently no-oping.
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/srv/proj", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-claude-42-1".into());
    d.set_sessions(vec![s]);
    d.render();
    let rect = d.app.last_table_rect.expect("table rect set on render");
    let (col, row) = (rect.x + 1, rect.y + 2);

    assert!(d.click(col, row).is_none(), "first click only selects");
    match d.click(col, row) {
        Some(Action::AttachRemoteRunning {
            host, pool_session, ..
        }) => {
            assert_eq!(host, HostId("box".into()));
            assert_eq!(pool_session, "cm-claude-42-1");
        }
        other => panic!("expected AttachRemoteRunning, got {other:?}"),
    }
}

#[test]
fn o_inherits_focused_session_host_directory_and_agent() {
    use crate::agent::AgentKind;
    use crate::state::HostId;

    for host in [HostId::local(), HostId("box".into())] {
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            let mut d = TestDashboard::new(120, 15);
            d.app.new_session_agent = if agent == AgentKind::Claude {
                AgentKind::Codex
            } else {
                AgentKind::Claude
            };
            let mut focused = session(1, "/work/myproj", SessionStatus::Active);
            focused.host = host.clone();
            focused.agent = agent;
            d.set_sessions(vec![focused]);

            match d.press(KeyCode::Char('o')) {
                Some(Action::NewSessionSplit {
                    host: actual_host,
                    cwd,
                    agent: actual_agent,
                    worktree,
                }) => {
                    assert_eq!(actual_host, host);
                    assert_eq!(cwd, "/work/myproj");
                    assert_eq!(actual_agent, agent);
                    assert_eq!(worktree, None);
                }
                other => panic!("expected NewSessionSplit, got {other:?}"),
            }
        }
    }
}

#[test]
fn o_opens_workdir_picker_when_no_session_selected() {
    let mut d = TestDashboard::new(120, 10);
    let action = d.press(KeyCode::Char('o'));
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(picker_input_text(&d.app).is_empty());
}

// =============================================================================
// The footer, the status line and the message log
// =============================================================================

#[test]
fn q_sets_should_quit() {
    let mut d = TestDashboard::new(120, 10);
    assert!(!d.app.should_quit);
    d.press(KeyCode::Char('q'));
    assert!(d.app.should_quit);
}

#[test]
fn status_messages_float_above_the_footer_and_stack() {
    let mut d = TestDashboard::new(100, 24);
    d.app.set_status("Copied session ID".to_string(), false);
    d.app.set_status("Push failed".to_string(), true);
    let out = d.render();
    assert!(out.contains("Copied session ID"), "{out}");
    assert!(out.contains("Push failed"), "{out}");
    let footer = out.lines().last().unwrap();
    assert!(!footer.contains("Push failed"));
    assert!(!footer.contains("Copied session ID"));
    let buf = d.terminal.backend().buffer();
    let (info_x, info_y) = find_cell(buf, "Copied session ID").unwrap();
    let (error_x, error_y) = find_cell(buf, "Push failed").unwrap();
    assert!(info_x > 40 && error_x > 40);
    assert!(info_y < error_y && error_y < 23);

    // Success expires independently; errors require the dismissal command.
    d.app
        .notifications
        .tick(std::time::Instant::now() + std::time::Duration::from_secs(6));
    let out = d.render();
    assert!(!out.contains("Copied session ID"), "{out}");
    assert!(out.contains("Push failed"), "{out}");
    d.press(KeyCode::Char('x'));
    assert!(!d.render().contains("Push failed"));
    assert_eq!(d.app.messages.len(), 2);
}

#[test]
fn notification_close_button_does_not_select_the_obscured_session() {
    let mut d = TestDashboard::new(100, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    d.app.set_status("Click to dismiss".into(), true);
    d.render();
    let before = d.app.table_state.selected();
    let (x, y) = find_cell(d.terminal.backend().buffer(), "Error").unwrap();
    // The right-hand × is the close button, after the severity label.
    let row = d.terminal.backend().buffer();
    let close_x = (x + 1..100)
        .rev()
        .find(|col| row[(*col, y)].symbol() == "×")
        .unwrap();
    d.click(close_x, y);
    assert!(!d.render().contains("Click to dismiss"));
    assert_eq!(d.app.table_state.selected(), before);
}

#[test]
fn x_dismisses_the_oldest_notification_and_shift_x_closes_the_session() {
    let mut d = TestDashboard::new(100, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    d.app.set_status("Older failure".into(), true);
    d.app.set_status("Newest failure".into(), true);
    let out = d.render();
    assert!(!out.contains("dismiss oldest"), "{out}");
    assert!(d.press(KeyCode::Char('x')).is_none());
    let out = d.render();
    assert!(!out.contains("Older failure"), "{out}");
    assert!(out.contains("Newest failure"), "{out}");

    // Uppercase X still closes the selected session while a popup is visible.
    assert!(matches!(
        d.app
            .handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT)),
        Some(Action::KillSession { .. })
    ));
    assert!(d.render().contains("Newest failure"));
    assert!(d.press(KeyCode::Char('x')).is_none());
    assert!(!d.render().contains("Newest failure"));
    assert!(
        d.press(KeyCode::Char('x')).is_none(),
        "no popup must mean no action"
    );
}

/// Every status goes through the shared notification path, so history remains
/// available after a popup is dismissed or expires.
#[test]
fn space_m_opens_the_message_log_and_esc_closes_it() {
    let mut d = TestDashboard::new(120, 20);
    d.app.set_status("Copied session ID".to_string(), false);
    d.app
        .set_status("Kill failed: host is unreachable".to_string(), true);

    // Both notifications are visible until dismissed or expired.
    let footer = d.render();
    assert!(footer.contains("Kill failed"), "{footer}");
    assert!(footer.contains("Copied session ID"), "{footer}");

    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('m'));
    assert_eq!(d.app.input_mode, InputMode::Messages);
    let out = d.render();
    assert!(out.contains("Messages"), "{out}");
    assert!(out.contains("Copied session ID"), "{out}");
    assert!(out.contains("Kill failed"), "{out}");

    // A stray key is swallowed by the pager rather than reaching the list
    // underneath — `X` here must not kill the selected session.
    d.press(KeyCode::Char('X'));
    assert_eq!(d.app.input_mode, InputMode::Messages);

    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.message_view.is_none());
}

/// The popup opens parked on the newest message: that's what the user pressed
/// the key to read. `usize::MAX` is only a request — the draw is what knows the
/// line count, so the clamp has to survive the first frame.
#[test]
fn the_message_log_opens_at_the_newest_entry() {
    let mut d = TestDashboard::new(80, 14);
    for i in 0..40 {
        d.app.set_status(format!("message {i}"), false);
    }
    d.app.open_message_log();
    let out = d.render();
    assert!(out.contains("message 39"), "{out}");
    assert!(!out.contains("message 0 "), "{out}");

    // `g` goes to the top, and the oldest kept entry is there.
    d.press(KeyCode::Char('g'));
    let out = d.render();
    assert!(out.contains("message 0"), "{out}");
    assert_eq!(d.app.message_view.as_ref().map(|v| v.scroll), Some(0));

    // `G` parks at the bottom again, clamped to a real offset by the draw.
    d.press(KeyCode::Char('G'));
    let out = d.render();
    assert!(out.contains("message 39"), "{out}");
    let view = d.app.message_view.as_ref().expect("still open");
    assert!(
        view.scroll < 40,
        "scroll clamped to the last page: {}",
        view.scroll
    );
}

#[test]
fn update_inbox_shows_the_whole_new_release_until_the_version_is_acknowledged() {
    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    let bindings = temp.path().join("window-bindings.json");
    crate::state::write_json_atomic(
        &overrides,
        &serde_json::json!({"last_dashboard_version": "0.10.0"}),
    )
    .unwrap();
    let mut d = TestDashboard::new(100, 30);
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(overrides, "0.11.0");
    d.app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(
        d.app
            .dashboard_state
            .begin_startup(&bindings, super::announcements::ANNOUNCEMENTS)
            .unwrap(),
    );
    let out = d.render();
    assert!(out.contains("What's new"), "{out}");
    assert!(
        out.contains("Upgrade servers for the notification yellow dot"),
        "{out}"
    );
    assert!(out.contains("Session shortcuts changed"), "{out}");
    assert!(out.contains("1/2"), "{out}");
    assert!(out.contains("Warning"), "{out}");
    assert!(out.contains("miao-server"), "{out}");
    d.app.save_overrides();
    assert_eq!(
        d.app
            .dashboard_state
            .begin_startup(&bindings, super::announcements::ANNOUNCEMENTS)
            .unwrap()
            .len(),
        2
    );
    d.press(KeyCode::Enter);
    assert!(d.app.upgrade_notices.is_some());
    let out = d.render();
    assert!(out.contains("2/2"), "{out}");
    assert!(out.contains("2 read"), "{out}");
    d.press(KeyCode::Enter);
    d.app.save_overrides();
    assert!(
        d.app
            .dashboard_state
            .begin_startup(&bindings, super::announcements::ANNOUNCEMENTS)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn update_inbox_enter_skips_read_items_and_waits_for_unseen_details() {
    use super::announcements::tests::EXAMPLE_ANNOUNCEMENTS;

    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    let mut d = TestDashboard::new(100, 30);
    d.app.dashboard_state =
        super::dashboard_state::DashboardState::new(overrides.clone(), "0.13.0");
    d.app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(
        super::announcements::pending(EXAMPLE_ANNOUNCEMENTS, None, &semver::Version::new(0, 13, 0))
            .unwrap(),
    );
    // Input before the first frame cannot acknowledge unseen announcements.
    d.press(KeyCode::Enter);
    let out = d.render();
    assert!(out.contains("1/4 · 1 read"), "{out}");
    assert!(out.contains("setting = \"new\""), "{out}");
    let buffer = d.terminal.backend().buffer();
    let detail = find_cell(buffer, "setting =").unwrap();
    let warning = find_cell(buffer, "Warning Configuration format changed").unwrap();
    let update = find_cell(buffer, "Update  Session shortcuts changed").unwrap();
    assert!(detail.1 < warning.1 && warning.1 < update.1);

    let next = find_cell(buffer, "Next unread").expect(&out);
    d.click(next.0, next.1);
    // Neither another click nor Enter can skip the new item before it renders.
    d.click(next.0, next.1);
    d.press(KeyCode::Enter);
    let out = d.render();
    assert!(out.contains("2/4 · 2 read"), "{out}");
    assert!(out.contains("Review connection settings."), "{out}");
    d.press(KeyCode::End);
    let out = d.render();
    assert!(out.contains("4/4 · 3 read"), "{out}");
    // Wrap past both read warnings to the one remaining unread update.
    d.press(KeyCode::Enter);
    d.press(KeyCode::Enter);
    assert!(d.app.upgrade_notices.is_some());
    assert!(!overrides.exists());
    let out = d.render();
    assert!(out.contains("3/4 · 4 read"), "{out}");
    assert!(out.contains("Shortcut migration"), "{out}");
    assert!(out.contains("Enter: Got it"), "{out}");
    d.press(KeyCode::Enter);
    assert!(d.app.upgrade_notices.is_none());
    let saved: serde_json::Value = crate::state::read_json(&overrides).unwrap();
    assert_eq!(
        saved,
        serde_json::json!({"last_dashboard_version": "0.13.0"})
    );
}

#[test]
fn update_inbox_postponing_preserves_the_version_and_resets_read_status() {
    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    let bindings = temp.path().join("window-bindings.json");
    crate::state::write_json_atomic(
        &overrides,
        &serde_json::json!({"last_dashboard_version": "0.10.0"}),
    )
    .unwrap();
    let mut d = TestDashboard::new(100, 30);
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(overrides, "0.11.0");
    for _ in 0..2 {
        d.app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(
            d.app
                .dashboard_state
                .begin_startup(&bindings, super::announcements::ANNOUNCEMENTS)
                .unwrap(),
        );
        let out = d.render();
        assert!(out.contains("1/2 · 1 read"), "{out}");
        d.press(KeyCode::Enter);
        let out = d.render();
        assert!(out.contains("2/2 · 2 read"), "{out}");
        d.press(KeyCode::Esc);
        assert!(d.app.upgrade_notices.is_none());
        d.app.save_overrides();
        assert_eq!(
            d.app
                .dashboard_state
                .load()
                .unwrap()
                .last_dashboard_version
                .as_deref(),
            Some("0.10.0")
        );
    }
}

#[test]
fn shortcut_notice_spaces_and_highlights_toml_with_copy_on_the_bottom_border() {
    let temp = tempfile::tempdir().unwrap();
    let mut d = TestDashboard::new(100, 40);
    d.show_shortcut_notice(temp.path());
    let out = d.render();
    let buffer = d.terminal.backend().buffer();
    let intro = find_cell(buffer, "config.toml.").expect(&out);
    let language = find_cell(buffer, "TOML").expect(&out);
    let table = find_cell(buffer, "[keybinds]").expect(&out);
    let key = find_cell(buffer, "close_session").expect(&out);
    let value = find_cell(buffer, "\"x\"").expect(&out);
    let restart = find_cell(buffer, "Restart miao").expect(&out);
    assert!(language.1 >= intro.1 + 2);
    assert_eq!(table.1, language.1 + 2);
    assert_eq!(key.1, table.1 + 2);
    assert!(restart.1 >= key.1 + 3);
    let ui = &crate::config::get().colors.ui;
    assert_eq!(buffer[table].fg, ui.title_fg);
    assert_eq!(buffer[key].fg, ui.title_fg);
    assert_eq!(buffer[value].fg, ui.attention_fg);
    assert_ne!(buffer[key].fg, buffer[intro].fg);
    let copy = find_cell(buffer, "Copy snippet").expect(&out);
    let done = find_cell(buffer, "Enter: Got it").expect(&out);
    assert_eq!(copy.1, done.1 + 1);
    assert_eq!(buffer[(copy.0 - 5, copy.1)].symbol(), "╰");
    assert!(matches!(
        d.click(copy.0, copy.1),
        Some(Action::CopyUpgradeSnippet(_))
    ));
}

#[test]
fn shortcut_notice_acknowledges_once_without_triggering_the_underlying_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    let mut d = TestDashboard::new(100, 36);
    d.app.confirm_action(
        "Restart missing sessions?".into(),
        "restart",
        Action::RestartAll {
            sessions: Vec::new(),
        },
    );
    d.show_shortcut_notice(temp.path());
    let out = d.render();
    assert!(out.contains("Session shortcuts changed"), "{out}");
    assert!(out.contains("close_session = \"x\""), "{out}");
    assert!(out.contains("dismiss_notification = []"), "{out}");
    assert!(
        !overrides.exists(),
        "drawing must not acknowledge the notice"
    );
    for key in [KeyCode::Char('x'), KeyCode::Char('X'), KeyCode::Char('y')] {
        assert!(d.press(key).is_none());
        assert!(d.app.upgrade_notices.is_some());
        assert!(d.app.confirmation.is_some());
    }
    assert!(d.press(KeyCode::Enter).is_none());
    assert!(d.app.upgrade_notices.is_none());
    assert_eq!(
        d.app
            .dashboard_state
            .load()
            .unwrap()
            .last_dashboard_version
            .as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_some());
    assert!(matches!(
        d.press(KeyCode::Char('y')),
        Some(Action::RestartAll { .. })
    ));
}

#[test]
fn shortcut_notice_copies_a_working_restore_snippet_without_acknowledging() {
    use super::keymap::{Command, Keymap};

    let temp = tempfile::tempdir().unwrap();
    for (width, height) in [(100, 24), (40, 12), (24, 12)] {
        let mut d = TestDashboard::new(width, height);
        d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
        d.show_shortcut_notice(temp.path());
        // The copy control stays reachable even when the content needs scrolling.
        for _ in 0..30 {
            d.press(KeyCode::Down);
        }
        let out = d.render();
        let at = find_cell(d.terminal.backend().buffer(), "Copy snippet").expect(&out);
        let done_at = find_cell(d.terminal.backend().buffer(), "Enter: Got it").expect(&out);
        let selected = d.selected();
        for action in [d.click(at.0, at.1), d.press(KeyCode::Char('c'))] {
            let Some(Action::CopyUpgradeSnippet(text)) = action else {
                panic!("expected a snippet clipboard action, got {action:?}");
            };
            assert_eq!(
                text,
                "[keybinds]\nclose_session = \"x\"\ndismiss_notification = []"
            );
            let config: crate::config::Config = toml::from_str(&text).unwrap();
            let (keymap, warnings) = Keymap::from_config(&config.keybinds);
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(
                keymap.primary_key(Command::CloseSession).as_deref(),
                Some("x")
            );
            assert_eq!(keymap.keys_for(Command::DismissNotification), None);
            d.app.keymap = keymap;
        }
        assert!(d.app.upgrade_notices.is_some());
        assert_eq!(d.selected(), selected);
        assert!(!temp.path().join("dashboard-overrides.json").exists());
        d.app.upgrade_notices.as_mut().unwrap().copy_feedback = Some("Snippet copied".into());
        let out = d.render();
        assert!(out.contains("Snippet copied"), "{out}");
        assert!(!out.contains("Copy snippet"), "{out}");
        let copied_at = find_cell(d.terminal.backend().buffer(), "Snippet copied").expect(&out);
        assert_eq!(copied_at.1, at.1, "feedback replaces the border hint");
        assert_eq!(
            find_cell(d.terminal.backend().buffer(), "Enter: Got it"),
            Some(done_at),
            "copy feedback must not move the controls"
        );
        assert!(matches!(
            d.click(copied_at.0, copied_at.1),
            Some(Action::CopyUpgradeSnippet(_))
        ));
        d.press(KeyCode::Enter);
        assert!(matches!(
            d.press(KeyCode::Char('x')),
            Some(Action::KillSession { .. })
        ));
        // Use a fresh state file for the next viewport.
        std::fs::remove_file(temp.path().join("dashboard-overrides.json")).unwrap();
    }
}

#[test]
fn shortcut_notice_mouse_acknowledgement_and_quit_have_distinct_persistence() {
    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    let mut d = TestDashboard::new(100, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    d.show_shortcut_notice(temp.path());
    let out = d.render();
    let selected = d.selected();
    assert!(d.click(0, 0).is_none());
    assert_eq!(d.selected(), selected);
    assert!(d.app.upgrade_notices.is_some());
    d.press_ctrl(KeyCode::Char('c'));
    assert!(d.app.should_quit);
    assert!(
        !overrides.exists(),
        "quitting without acknowledgement shows it next time"
    );
    d.app.should_quit = false;
    let at = find_cell(d.terminal.backend().buffer(), "Got it").expect(&out);
    assert!(d.click(at.0, at.1).is_none());
    assert!(d.app.upgrade_notices.is_none());
    assert_eq!(d.selected(), selected);
    assert_eq!(
        d.app
            .dashboard_state
            .load()
            .unwrap()
            .last_dashboard_version
            .as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn update_inbox_browses_without_acknowledging_and_preserves_the_underlying_prompt() {
    use super::announcements::tests::EXAMPLE_ANNOUNCEMENTS;
    use super::upgrade_notices::UpgradeNotices;
    use crossterm::event::KeyEventKind;

    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    let bindings = temp.path().join("window-bindings.json");
    crate::state::write_json_atomic(
        &overrides,
        &serde_json::json!({"last_dashboard_version": "0.10.0"}),
    )
    .unwrap();
    let mut d = TestDashboard::new(100, 30);
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(overrides, "0.12.0");
    d.app.upgrade_notices = UpgradeNotices::new(
        d.app
            .dashboard_state
            .begin_startup(&bindings, EXAMPLE_ANNOUNCEMENTS)
            .unwrap(),
    );
    d.app.confirm_action(
        "Recover sessions?".into(),
        "restart",
        Action::RestartAll { sessions: vec![] },
    );
    let out = d.render();
    for text in [
        "What's new",
        "Session shortcuts changed",
        "Configuration format changed",
        "Connection policy changed",
        "Details · Warning · v0.12.0",
        "setting = \"new\"",
        "1/3",
    ] {
        assert!(out.contains(text), "missing {text}: {out}");
    }
    assert!(!out.contains("A later change"), "{out}");
    let copy_at = find_cell(d.terminal.backend().buffer(), "Copy snippet").expect(&out);
    assert!(
        matches!(d.click(copy_at.0, copy_at.1), Some(Action::CopyUpgradeSnippet(text)) if text == "[example]\nsetting = \"new\"")
    );
    d.app.upgrade_notices.as_mut().unwrap().copy_feedback = Some("Snippet copied".into());
    // Key repeats cannot dismiss the entire batch.
    d.app.handle_key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(d.app.upgrade_notices.is_some());
    d.press(KeyCode::Down);
    // An old copy hitbox must not act on a newly selected item.
    assert!(d.click(copy_at.0, copy_at.1).is_none());
    let out = d.render();
    assert!(out.contains("Review connection settings."), "{out}");
    assert!(out.contains("2/3"), "{out}");
    assert!(!out.contains("Copy snippet"), "{out}");
    assert!(!out.contains("Snippet copied"), "{out}");
    assert!(d.press(KeyCode::Char('c')).is_none());
    let at = find_cell(d.terminal.backend().buffer(), "Session shortcuts changed").expect(&out);
    d.click(at.0, at.1);
    assert!(d.render().contains("Shortcut migration"));
    d.press(KeyCode::Tab);
    let out = d.render();
    assert!(out.contains("v0.11.0 · focused"), "{out}");
    d.press(KeyCode::Down);
    assert!(
        d.render().contains("Shortcut migration"),
        "details scroll must not select another item"
    );
    d.press(KeyCode::Tab);
    d.press(KeyCode::Home);
    assert!(d.render().contains("setting = \"new\""));
    d.app.save_overrides();
    d.press_ctrl(KeyCode::Char('c'));
    assert!(d.app.should_quit);
    assert_eq!(
        d.app
            .dashboard_state
            .begin_startup(&bindings, EXAMPLE_ANNOUNCEMENTS)
            .unwrap()
            .len(),
        3
    );
    d.app.should_quit = false;
    let out = d.render();
    let at = find_cell(d.terminal.backend().buffer(), "Got it").expect(&out);
    d.click(at.0, at.1);
    assert!(d.app.upgrade_notices.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_some());
    assert!(
        d.app
            .dashboard_state
            .begin_startup(&bindings, EXAMPLE_ANNOUNCEMENTS)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        d.app
            .dashboard_state
            .load()
            .unwrap()
            .last_dashboard_version
            .as_deref(),
        Some("0.12.0")
    );
}

#[test]
fn update_inbox_scrolls_details_independently_and_uses_active_host_binding() {
    let temp = tempfile::tempdir().unwrap();
    let cfg: crate::config::Config = toml::from_str("[keybinds]\nmanage_hosts = \"f6\"").unwrap();
    let mut d = TestDashboard::new(70, 20);
    d.app.keymap = super::keymap::Keymap::from_config(&cfg.keybinds).0;
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(
        temp.path().join("dashboard-overrides.json"),
        "0.11.0",
    );
    d.app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(
        super::announcements::pending(
            super::announcements::ANNOUNCEMENTS,
            None,
            &semver::Version::new(0, 11, 0),
        )
        .unwrap(),
    );
    let out = d.render();
    assert!(out.contains("1/2"), "{out}");
    assert!(
        out.contains("Upgrade servers for the notification yellow dot"),
        "{out}"
    );
    assert!(!out.contains("Direct-local sessions"), "{out}");
    assert!(out.contains("more ↓"), "{out}");
    let at = find_cell(d.terminal.backend().buffer(), "Action required").expect(&out);
    message_mouse(&mut d, MouseEventKind::ScrollDown, at);
    let scrolled = d.render();
    assert_ne!(scrolled, out);
    assert!(scrolled.contains("1/2"), "{scrolled}");
    message_mouse(&mut d, MouseEventKind::ScrollUp, at);
    assert_eq!(d.render(), out);
    d.press(KeyCode::Tab);
    d.press(KeyCode::End);
    let out = d.render();
    assert!(out.contains("F6  Open Hosts"), "{out}");
    assert!(out.contains("↑ more"), "{out}");
    assert!(out.contains("Direct-local sessions"), "{out}");
    assert!(out.contains("1/2"), "{out}");
    // Scrolling outside the overlay never moves either panel.
    message_mouse(&mut d, MouseEventKind::ScrollUp, (0, 0));
    assert_eq!(d.render(), out);
    d.press(KeyCode::Tab);
    d.press(KeyCode::Down);
    let out = d.render();
    assert!(out.contains("2/2"), "{out}");
    assert!(
        out.contains("To avoid closing a session by mistake"),
        "selection resets detail scroll: {out}"
    );
    assert!(out.contains("Copy snippet"), "{out}");
}

#[test]
fn update_inbox_list_scrolling_keeps_mouse_targets_on_visible_items() {
    use super::announcements::tests::EXAMPLE_ANNOUNCEMENTS;
    let mut d = TestDashboard::new(60, 16);
    d.app.upgrade_notices = super::upgrade_notices::UpgradeNotices::new(
        super::announcements::pending(EXAMPLE_ANNOUNCEMENTS, None, &semver::Version::new(0, 13, 0))
            .unwrap(),
    );
    d.press(KeyCode::End);
    let out = d.render();
    assert!(out.contains("4/4"), "{out}");
    assert!(!out.contains("Session shortcuts changed"), "{out}");
    let at = find_cell(d.terminal.backend().buffer(), "Update  A later change").expect(&out);
    d.click(at.0, at.1);
    assert!(d.render().contains("Not yet applicable"));
    // The wheel changes list selection even while details have keyboard focus.
    d.press(KeyCode::Tab);
    message_mouse(&mut d, MouseEventKind::ScrollUp, at);
    let out = d.render();
    assert!(out.contains("3/4"), "{out}");
    assert!(out.contains("Shortcut migration"), "{out}");
    message_mouse(&mut d, MouseEventKind::ScrollUp, at);
    let out = d.render();
    assert!(out.contains("2/4"), "{out}");
    assert!(out.contains("Action required"), "{out}");
    message_mouse(&mut d, MouseEventKind::ScrollUp, at);
    let out = d.render();
    assert!(out.contains("1/4"), "{out}");
    assert!(matches!(
        d.press(KeyCode::Char('c')),
        Some(Action::CopyUpgradeSnippet(_))
    ));
    for (width, height) in [(1, 1), (20, 6), (40, 12), (100, 30)] {
        d.terminal.backend_mut().resize(width, height);
        d.terminal
            .resize(ratatui::layout::Rect::new(0, 0, width, height))
            .unwrap();
        for key in [KeyCode::Tab, KeyCode::End, KeyCode::PageDown, KeyCode::Home] {
            d.press(key);
            d.render();
        }
    }
}

#[test]
fn shortcut_notice_reports_a_failed_version_save_without_blocking_the_dashboard() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    std::fs::write(&file, "cannot hold a child").unwrap();
    let mut d = TestDashboard::new(100, 24);
    d.show_shortcut_notice(&file);
    d.render();
    d.press(KeyCode::Enter);
    assert!(d.app.upgrade_notices.is_none());
    assert!(d.app.status_is_error);
    assert!(
        d.app
            .status_msg
            .as_deref()
            .unwrap()
            .contains("may appear again")
    );
}

#[test]
fn preference_migrations_and_saves_preserve_the_dashboard_version() {
    let temp = tempfile::tempdir().unwrap();
    let overrides = temp.path().join("dashboard-overrides.json");
    crate::state::write_json_atomic(
        &overrides,
        &serde_json::json!({"last_dashboard_version": "0.10.0"}),
    )
    .unwrap();
    let mut d = TestDashboard::new(100, 24);
    d.show_shortcut_notice(temp.path());
    // load_overrides may migrate preferences and save them during startup,
    // before the popup is rendered or acknowledged.
    d.app.load_overrides();
    assert_eq!(
        d.app
            .dashboard_state
            .load()
            .unwrap()
            .last_dashboard_version
            .as_deref(),
        Some("0.10.0")
    );
    d.render();
    d.press(KeyCode::Enter);
    d.app.save_overrides();
    assert_eq!(
        d.app
            .dashboard_state
            .load()
            .unwrap()
            .last_dashboard_version
            .as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert!(
        d.app
            .dashboard_state
            .begin_startup(
                &temp.path().join("window-bindings.json"),
                super::announcements::ANNOUNCEMENTS
            )
            .unwrap()
            .is_empty()
    );
}

#[test]
fn close_session_and_notification_dismissal_config_drive_the_notice_and_actions() {
    use super::keymap::Keymap;
    let cfg: crate::config::Config = toml::from_str(
        r#"
        [keybinds]
        close_session = "delete"
        dismiss_notification = ["f8", "space d"]
    "#,
    )
    .unwrap();
    let (keymap, warnings) = Keymap::from_config(&cfg.keybinds);
    assert!(warnings.is_empty(), "{warnings:?}");
    let temp = tempfile::tempdir().unwrap();
    let mut d = TestDashboard::new(100, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    d.app.keymap = keymap;
    d.show_shortcut_notice(temp.path());
    let out = d.render();
    assert!(out.contains("Del  Close selected session"), "{out}");
    assert!(out.contains("F8"), "{out}");
    assert!(out.contains("Space d"), "{out}");
    d.press(KeyCode::Esc);
    d.app.set_status("Visible error".into(), true);
    assert!(d.press(KeyCode::Char('x')).is_none());
    assert!(d.press(KeyCode::Char('X')).is_none());
    let out = d.render();
    assert!(out.contains("Visible error"), "{out}");
    assert!(!out.contains("dismiss oldest"), "{out}");
    assert!(d.press(KeyCode::F(8)).is_none());
    assert!(!d.render().contains("Visible error"));
    d.app.set_status("Second error".into(), true);
    d.press(KeyCode::Char(' '));
    assert!(d.press(KeyCode::Char('d')).is_none());
    assert!(!d.render().contains("Second error"));
    assert!(matches!(
        d.press(KeyCode::Delete),
        Some(Action::KillSession { .. })
    ));
}

#[test]
fn shortcut_notice_handles_unbound_actions_and_small_terminals() {
    use super::keymap::Keymap;
    let cfg: crate::config::Config = toml::from_str(
        r#"
        [keybinds]
        close_session = []
        dismiss_notification = []
    "#,
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    for (width, height) in [(1, 1), (20, 6), (40, 12), (100, 24)] {
        let mut d = TestDashboard::new(width, height);
        d.app.keymap = Keymap::from_config(&cfg.keybinds).0;
        d.show_shortcut_notice(temp.path());
        let out = d.render();
        if width == 100 {
            assert!(out.contains("Unbound  Close selected session"), "{out}");
            assert!(
                out.contains("Unbound  Dismiss oldest notification"),
                "{out}"
            );
        }
        for _ in 0..20 {
            d.press(KeyCode::Down);
            d.render();
        }
        for _ in 0..20 {
            d.press(KeyCode::Up);
            d.render();
        }
    }
}

fn message_mouse(d: &mut TestDashboard, kind: MouseEventKind, at: (u16, u16)) -> Option<Action> {
    d.app.handle_mouse(MouseEvent {
        kind,
        column: at.0,
        row: at.1,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn message_panel_distinguishes_severity_and_local_time() {
    use super::notifications::Level;
    let mut d = TestDashboard::new(120, 22);
    for (level, text) in [
        (Level::Info, "Server connected"),
        (Level::Warning, "Server version needs attention"),
        (Level::Error, "Push failed: remote rejected the update"),
    ] {
        d.app.notify(level, text.into());
    }
    d.app.open_message_log();
    let out = d.render();
    assert!(out.contains("TIME (LOCAL)"), "{out}");
    assert!(out.contains("(-0s)"), "{out}");
    assert!(out.contains("release to copy"), "{out}");
    let ui = &crate::config::get().colors.ui;
    for (label, message, color) in [
        ("INFO", "Server connected", ui.header_fg),
        ("WARNING", "Server version", ui.attention_fg),
        ("ERROR", "Push failed", ui.error_fg),
    ] {
        let buffer = d.terminal.backend().buffer();
        let label_at = find_cell(buffer, label).unwrap();
        let text_at = find_cell(buffer, message).unwrap();
        assert_eq!(buffer[label_at].fg, color);
        assert_eq!(buffer[text_at].fg, color);
        assert_eq!(label_at.1, text_at.1);
    }
}

#[test]
fn message_panel_handles_empty_and_tiny_viewports() {
    for (width, height) in [(1, 1), (12, 5), (40, 10), (120, 24)] {
        let mut d = TestDashboard::new(width, height);
        d.app.open_message_log();
        let out = d.render();
        if width >= 40 {
            assert!(out.contains("No messages yet"), "{out}");
        }
        d.app
            .set_status("A long failure message with multiple words".into(), true);
        d.render();
    }
}

#[test]
fn message_mouse_selection_copies_original_text_in_both_directions() {
    for width in [44, 90, 120] {
        let mut d = TestDashboard::new(width, 30);
        let text = "START  a long message with spaces and wide 界 characters that wraps across several rows.\nA second source line END";
        d.app.set_status(text.into(), false);
        d.app.open_message_log();
        let out = d.render();
        let start = find_cell(d.terminal.backend().buffer(), "START").expect(&out);
        let end = find_cell(d.terminal.backend().buffer(), "END").expect(&out);
        let end = (end.0 + 2, end.1);
        assert!(end.1 > start.1);
        for (anchor, focus) in [(start, end), (end, start)] {
            assert!(
                message_mouse(&mut d, MouseEventKind::Down(MouseButton::Left), anchor).is_none()
            );
            assert!(
                message_mouse(&mut d, MouseEventKind::Drag(MouseButton::Left), focus).is_none()
            );
            d.render();
            assert!(
                d.terminal.backend().buffer()[start]
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED)
            );
            match message_mouse(&mut d, MouseEventKind::Up(MouseButton::Left), focus) {
                Some(Action::CopyMessageSelection(copied)) => assert_eq!(copied, text),
                other => panic!("expected a clipboard action, got {other:?}"),
            }
            // A second release must not copy twice.
            assert!(message_mouse(&mut d, MouseEventKind::Up(MouseButton::Left), focus).is_none());
        }
        // A click alone and dragging from metadata must never copy anything.
        d.click(start.0, start.1);
        assert!(message_mouse(&mut d, MouseEventKind::Up(MouseButton::Left), start).is_none());
        d.click(start.0 - 2, start.1);
        assert!(message_mouse(&mut d, MouseEventKind::Up(MouseButton::Left), end).is_none());
    }
}

#[test]
fn message_selection_handles_graphemes_reflow_and_arrivals() {
    let mut d = TestDashboard::new(110, 22);
    d.app.set_status("MARK 界e\u{301}👩‍💻 last".into(), false);
    d.app.open_message_log();
    d.render();
    let (x, y) = find_cell(d.terminal.backend().buffer(), "MARK").unwrap();
    // Start on the second cell of the wide glyph, finish on the emoji's tail.
    d.click(x + 6, y);
    message_mouse(&mut d, MouseEventKind::Drag(MouseButton::Left), (x + 9, y));
    let action = message_mouse(&mut d, MouseEventKind::Up(MouseButton::Left), (x + 9, y));
    assert!(matches!(action, Some(Action::CopyMessageSelection(text)) if text == "界e\u{301}👩‍💻"));
    d.app.set_status("a later message".into(), false);
    d.terminal.backend_mut().resize(44, 22);
    d.terminal
        .resize(ratatui::layout::Rect::new(0, 0, 44, 22))
        .unwrap();
    d.render();
    let (x, y) = find_cell(d.terminal.backend().buffer(), "MARK").unwrap();
    let buffer = d.terminal.backend().buffer();
    assert!(
        !buffer[(x, y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    );
    assert!(
        buffer[(x + 5, y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    );
    assert!(
        buffer[(x + 8, y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    );
}

#[test]
fn message_wheel_scroll_can_extend_selection_across_entries() {
    let mut d = TestDashboard::new(100, 16);
    for i in 0..30 {
        d.app.set_status(format!("entry {i:02}"), false);
    }
    d.app.open_message_log();
    d.render();
    d.press(KeyCode::Char('g'));
    d.render();
    let start = find_cell(d.terminal.backend().buffer(), "entry 00").unwrap();
    d.click(start.0, start.1);
    message_mouse(&mut d, MouseEventKind::ScrollDown, start);
    let out = d.render();
    assert!(d.app.message_view.as_ref().unwrap().scroll > 0);
    let end = find_cell(d.terminal.backend().buffer(), "entry 05").expect(&out);
    let action = message_mouse(
        &mut d,
        MouseEventKind::Up(MouseButton::Left),
        (end.0 + 7, end.1),
    );
    let expected = (0..=5)
        .map(|i| format!("entry {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(matches!(action, Some(Action::CopyMessageSelection(text)) if text == expected));
    message_mouse(&mut d, MouseEventKind::ScrollUp, start);
    d.render();
    assert_eq!(d.app.message_view.as_ref().unwrap().scroll, 0);
}

// =============================================================================
// The preferences overlay
// =============================================================================

#[test]
fn space_a_picker_sets_default_new_session_backend() {
    use crate::agent::AgentKind;
    let mut d = TestDashboard::new(120, 10);

    // With no focused session, the header and picker use the saved default.
    assert_eq!(d.app.new_session_agent, AgentKind::Claude);
    assert!(d.render().contains("Default agent: Claude"));
    d.press(KeyCode::Char('O'));
    for c in "/work/project".chars() {
        d.press(KeyCode::Char(c));
    }
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { agent, .. }) => assert_eq!(agent, AgentKind::Claude),
        _ => panic!("expected NewSessionSplit"),
    }

    // Agents live in the prefs overlay: disable Claude so Codex becomes first
    // enabled (and thus the default).
    d.press(KeyCode::Char(','));
    assert_eq!(d.app.input_mode, InputMode::Prefs);
    d.press(KeyCode::Char('x'));
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert_eq!(d.app.new_session_agent, AgentKind::Codex);
    assert!(d.render().contains("Default agent: Codex"));
    d.press(KeyCode::Char('O'));
    for c in "/work/project".chars() {
        d.press(KeyCode::Char(c));
    }
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { agent, .. }) => assert_eq!(agent, AgentKind::Codex),
        _ => panic!("expected NewSessionSplit"),
    }
}

#[test]
fn prefs_hides_terminal_unless_this_dashboard_is_kitty() {
    let mut d = TestDashboard::new(120, 24);
    d.press(KeyCode::Char(','));
    let out = d.render();
    assert!(
        !out.contains("Terminal"),
        "identity None must hide the kitty password category:\n{out}"
    );
    d.press(KeyCode::Esc);

    d.app.terminal_identity = Some("kitty:me".into());
    d.press(KeyCode::Char(','));
    let out = d.render();
    assert!(
        out.contains("Terminal"),
        "a kitty identity must show the password category:\n{out}"
    );
}

#[test]
fn task_idle_toggle_and_preferences_persist_across_sessions_and_hosts() {
    use super::tasks::TaskRule;
    const CHILD: &str = "CM_TEST_IDLE_TASK_PREFS";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::task_idle_toggle_and_preferences_persist_across_sessions_and_hosts",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_RUNTIME_DIR", dir.path().join("run"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Idle task preferences failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut d = TestDashboard::new(120, 28);
    d.app.prevent_sleep_enabled = false;
    let dir = tempfile::tempdir().unwrap();
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(
        dir.path().join("dashboard-overrides.json"),
        env!("CARGO_PKG_VERSION"),
    );
    let command = "uv run carver view --port 8011";
    let mut task = session(1, "/home/test/project", SessionStatus::BackgroundActive);
    task.background_commands = vec![command.into()];
    let mut other = task.clone();
    other.launcher_pid = 2;
    other.host = crate::state::HostId("remote".into());
    let mut mixed = task.clone();
    mixed.launcher_pid = 3;
    mixed.background_commands.push("cargo test".into());
    d.set_sessions(vec![task, other, mixed]);
    let selected = d.app.selected_session_ref().unwrap().launcher_pid;
    d.press_toggle('i');
    assert_eq!(d.app.sessions[0].status, SessionStatus::Idle);
    assert_eq!(d.app.sessions[1].status, SessionStatus::Idle);
    assert_eq!(d.app.sessions[2].status, SessionStatus::BackgroundActive);
    assert_eq!(d.app.selected_session_ref().unwrap().launcher_pid, selected);
    assert_eq!(d.app.extra_prefs.task_rules, [TaskRule::new(command, true)]);
    let saved = d.app.dashboard_state.load().unwrap();
    assert_eq!(saved.prefs.task_rules, [TaskRule::new(command, true)]);
    d.app.extra_prefs.task_rules.clear();
    d.app.load_overrides();
    assert_eq!(d.app.extra_prefs.task_rules, [TaskRule::new(command, true)]);

    // Preferences edit a remembered command into a reusable pattern.
    d.press(KeyCode::Char(','));
    for _ in 0..6 {
        if d.render().contains("+ Add command") {
            break;
        }
        d.press(KeyCode::Char('l'));
    }
    assert!(d.render().contains(command));
    d.press(KeyCode::Enter);
    d.press_ctrl(KeyCode::Char('u'));
    for c in "uv run carver view --port *".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(
        d.app.extra_prefs.task_rules,
        [TaskRule::new("uv run carver view --port *", true)]
    );
    d.app.sessions[1].background_commands = vec!["uv run carver view --port 8010".into()];
    d.app.refresh_idle_tasks();
    assert_eq!(d.app.sessions[1].status, SessionStatus::Idle);
    d.press(KeyCode::Char('a'));
    for c in "cargo test".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(d.app.sessions[2].status, SessionStatus::Idle);
    d.press(KeyCode::Char('d'));
    assert_eq!(d.app.sessions[2].status, SessionStatus::BackgroundActive);
    assert_eq!(d.app.extra_prefs.task_rules.len(), 1);
    d.press(KeyCode::Esc);

    // The reverse toggle saves an exact Task override, retaining the wildcard
    // for other commands (including the other host's different port).
    d.press_toggle('i');
    assert_eq!(
        d.app.extra_prefs.task_rules,
        [
            TaskRule::new("uv run carver view --port *", true),
            TaskRule::new(command, false),
        ]
    );
    assert_eq!(d.app.sessions[0].status, SessionStatus::BackgroundActive);
    assert_eq!(d.app.sessions[1].status, SessionStatus::Idle);
    assert_eq!(d.app.sessions[2].status, SessionStatus::BackgroundActive);
    assert_eq!(d.app.selected_session_ref().unwrap().launcher_pid, selected);
    assert_eq!(
        d.app.dashboard_state.load().unwrap().prefs.task_rules,
        d.app.extra_prefs.task_rules
    );
    d.app.sessions[0].status = SessionStatus::Active;
    d.app.mark_dirty(Cursor::FollowSession);
    d.press_toggle('i');
    assert_eq!(d.app.sessions[0].status, SessionStatus::Active);
    assert_eq!(d.app.extra_prefs.task_rules.len(), 2);

    // Built-in servers and review waits can be forced to Task and inspected,
    // edited and reset in Preferences. This applies to pooled hosts too.
    d.app.sessions[0].status = SessionStatus::BackgroundActive;
    d.app.sessions[0].background_commands =
        vec!["npm run dev".into(), "r3 watch review_abc".into()];
    d.app.sessions[1].background_commands = d.app.sessions[0].background_commands.clone();
    d.app.refresh_idle_tasks();
    assert_eq!(d.app.sessions[0].status, SessionStatus::Idle);
    assert_eq!(d.app.sessions[1].status, SessionStatus::Idle);
    d.press_toggle('i');
    assert_eq!(d.app.sessions[0].status, SessionStatus::BackgroundActive);
    assert_eq!(d.app.sessions[1].status, SessionStatus::BackgroundActive);
    d.app.load_overrides();
    d.app.refresh_idle_tasks();
    assert_eq!(d.app.sessions[0].status, SessionStatus::BackgroundActive);
    d.press(KeyCode::Char(','));
    for _ in 0..6 {
        if d.render().contains("+ Add command") {
            break;
        }
        d.press(KeyCode::Char('l'));
    }
    let out = d.render();
    assert!(out.contains("Task  npm run dev"), "{out}");
    assert!(out.contains("Task  r3 watch review_abc"), "{out}");
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Char('t'));
    assert_eq!(d.app.sessions[0].status, SessionStatus::BackgroundActive);
    assert!(d.render().contains("Idle  npm run dev"));
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Char('r'));
    assert_eq!(d.app.sessions[0].status, SessionStatus::Idle);
    assert_eq!(d.app.sessions[1].status, SessionStatus::Idle);
    d.press(KeyCode::Char('k'));
    d.press(KeyCode::Char('r'));
    assert_eq!(d.app.sessions[0].status, SessionStatus::Idle);
}

#[test]
fn prefs_empty_kitty_password_submit_is_a_noop() {
    let _guard = crate::config::ConfigSlotGuard::install((*crate::config::get()).clone());
    let mut d = TestDashboard::new(120, 24);
    d.app.terminal_identity = Some("kitty:me".into());
    d.press(KeyCode::Char(','));
    for _ in 0..4 {
        d.press(KeyCode::Char('l'));
    }
    d.press(KeyCode::Enter);
    d.press_ctrl(KeyCode::Char('u'));
    for c in "secret".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(
        d.app.extra_prefs.kitty_rc_password.as_deref(),
        Some("secret")
    );

    d.press(KeyCode::Enter);
    d.press_ctrl(KeyCode::Char('u'));
    d.press(KeyCode::Enter);
    assert_eq!(
        d.app.extra_prefs.kitty_rc_password.as_deref(),
        Some("secret"),
        "empty Enter keeps the current override"
    );
}

#[test]
fn prefs_raising_warn_tokens_bumps_critical() {
    let _guard = crate::config::ConfigSlotGuard::install((*crate::config::get()).clone());
    let mut d = TestDashboard::new(120, 24);
    let crit = crate::config::get().thresholds.context_critical_tokens;
    d.press(KeyCode::Char(','));
    d.press(KeyCode::Char('l'));
    d.press(KeyCode::Char('l'));
    d.press(KeyCode::Enter);
    d.press_ctrl(KeyCode::Char('u'));
    for c in crit.to_string().chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    let warn = crit.clamp(1_000, 2_000_000);
    assert_eq!(d.app.extra_prefs.context_warning_tokens, Some(warn));
    assert_eq!(
        d.app.extra_prefs.context_critical_tokens,
        Some((warn + 5_000).min(2_000_000))
    );
}

#[test]
fn prefs_r_on_layout_clears_the_override() {
    let _guard = crate::config::ConfigSlotGuard::install((*crate::config::get()).clone());
    let mut d = TestDashboard::new(120, 24);
    d.press(KeyCode::Char(','));
    d.press(KeyCode::Char('l'));
    d.press(KeyCode::Enter);
    assert!(d.app.extra_prefs.sessions_layout.is_some());
    d.press(KeyCode::Char('r'));
    assert!(
        d.app.extra_prefs.sessions_layout.is_none(),
        "r must delete the override so TOML wins, not write stacked"
    );
}

#[test]
fn agent_logos_preferences_persist_and_reset_to_the_config_file() {
    const CHILD: &str = "CM_TEST_AGENT_LOGO_PREFS";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config/captain-miao");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "[ui.table]\nagent_logos = false\n",
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::agent_logos_preferences_persist_and_reset_to_the_config_file",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_RUNTIME_DIR", dir.path().join("run"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "logo preferences failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut d = TestDashboard::new(140, 30);
    assert!(!crate::config::get().ui.table.agent_logos);
    d.press(KeyCode::Char(','));
    d.press(KeyCode::Char('l'));
    d.press(KeyCode::Char('l'));
    for _ in 0..4 {
        d.press(KeyCode::Char('j'));
    }
    assert!(d.render().contains("Agent logos"));
    d.press(KeyCode::Enter);
    assert_eq!(d.app.extra_prefs.agent_logos, Some(true));
    assert!(crate::config::get().ui.table.agent_logos);
    let mut reopened = TestDashboard::new(140, 30);
    reopened.app.load_overrides();
    assert_eq!(reopened.app.extra_prefs.agent_logos, Some(true));
    d.press(KeyCode::Char('r'));
    assert_eq!(d.app.extra_prefs.agent_logos, None);
    assert!(!crate::config::get().ui.table.agent_logos);
    reopened.app.load_overrides();
    assert_eq!(reopened.app.extra_prefs.agent_logos, None);
}

#[test]
fn agent_logos_occupy_two_cells_before_context_and_obey_display_gates() {
    use crate::agent::AgentKind;
    let _guard = crate::config::ConfigSlotGuard::install(crate::config::Config::default());
    let mut d = TestDashboard::new(140, 24);
    d.app.logo.caps = Some(crate::terminal::graphics::CellSize { w: 8, h: 16 });
    let mut s = session(1, "/home/test/proj", SessionStatus::Active);
    s.context_tokens = Some(1000);
    d.set_sessions(vec![s.clone()]);
    let text = d.render();
    assert!(!text.contains('\u{100000}'));
    let ctx = text
        .lines()
        .find(|line| line.contains("Ctx"))
        .unwrap()
        .find("Ctx")
        .unwrap() as u16;
    let icon_x = ctx - 4; // Two-cell logo, column gap, then the right-aligned Ctx label.
    let row = d.app.last_table_rect.unwrap().y + 2;
    let mut wire = Vec::new();
    d.app
        .agent_logos
        .render(&mut wire, d.app.logo.caps)
        .unwrap();
    let wire = String::from_utf8(wire).unwrap();
    assert!(
        wire.contains(&format!("\x1b[{};{}H", row + 1, icon_x + 1)),
        "{text}"
    );
    assert!(wire.contains("c=2,r=1"));

    // Grok uses the xAI image in the same two-cell slot.
    s.agent = AgentKind::Grok;
    d.set_sessions(vec![s.clone()]);
    d.render();
    let mut wire = Vec::new();
    d.app
        .agent_logos
        .render(&mut wire, d.app.logo.caps)
        .unwrap();
    assert!(String::from_utf8(wire).unwrap().contains("a=p,i=7216,"));
    assert_eq!(d.terminal.backend().buffer()[(icon_x, row)].symbol(), " ");
    assert_eq!(
        d.terminal.backend().buffer()[(icon_x + 1, row)].symbol(),
        " "
    );

    // Unknown kinds remain identifiable without confusing them with a logo.
    s.agent = AgentKind::Unknown;
    d.set_sessions(vec![s]);
    d.render();
    assert_eq!(d.terminal.backend().buffer()[(icon_x, row)].symbol(), "?");

    let mut off = crate::config::Config::default();
    off.ui.table.agent_logos = false;
    {
        crate::config::replace(off);
        let text = d.render();
        let off_ctx = text
            .lines()
            .find(|line| line.contains("Ctx"))
            .unwrap()
            .find("Ctx")
            .unwrap() as u16;
        assert_eq!(
            off_ctx + 3,
            ctx,
            "the slot and its column gap must collapse"
        );
        crate::config::replace(crate::config::Config::default());
    }
    d.app.logo.caps = None;
    let unsupported = d.render();
    let unsupported_ctx = unsupported
        .lines()
        .find(|line| line.contains("Ctx"))
        .unwrap()
        .find("Ctx")
        .unwrap() as u16;
    assert_eq!(unsupported_ctx + 3, ctx);

    let mut narrow = TestDashboard::new(80, 24);
    narrow.app.logo.caps = Some(crate::terminal::graphics::CellSize { w: 8, h: 16 });
    narrow.set_sessions(vec![session(2, "/home/test/proj", SessionStatus::Active)]);
    assert!(!narrow.render().contains("Ctx"));
    let mut wire = Vec::new();
    narrow
        .app
        .agent_logos
        .render(&mut wire, narrow.app.logo.caps)
        .unwrap();
    assert!(wire.is_empty());
}

// =============================================================================
// Worktrees: arming, naming, and where they show
// =============================================================================

#[test]
fn workdir_picker_ctrl_t_overrides_backend_for_this_launch() {
    use crate::agent::AgentKind;
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);

    // Default stays Claude; `O` opens the workdir picker on Claude, named by
    // the popup's own settings line.
    d.press(KeyCode::Char('O'));
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(d.render().contains("Agent Claude"));

    // Ctrl-t flips the backend for this launch only — the settings line
    // follows, the persistent default does not.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(d.render().contains("Agent Codex"));
    assert_eq!(d.app.new_session_agent, AgentKind::Claude);

    // Submitting a free-form path launches with the overridden backend.
    for c in "/tmp/x".chars() {
        d.press(KeyCode::Char(c));
    }
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { agent, .. }) => assert_eq!(agent, AgentKind::Codex),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn workdir_picker_ctrl_t_cycles_every_enabled_agent_in_order() {
    use crate::agent::AgentKind;

    // A private PATH makes availability deterministic without changing the
    // environment of other tests. Only Claude is installed, but every enabled
    // agent must remain selectable, including those used on another host.
    const CHILD: &str = "CM_TEST_PICKER_AGENT_CYCLE";
    if std::env::var_os(CHILD).is_none() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::workdir_picker_ctrl_t_cycles_every_enabled_agent_in_order",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("PATH", bin)
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_RUNTIME_DIR", dir.path().join("run"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "picker cycle failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let _guard = crate::config::ConfigSlotGuard::install(crate::config::Config::default());
    let all: Vec<_> = AgentKind::ALL.iter().map(|a| (*a, true)).collect();
    let reordered: Vec<_> = AgentKind::ALL
        .iter()
        .rev()
        .map(|a| (*a, *a != AgentKind::Codex))
        .collect();
    for order in [all, reordered] {
        let enabled: Vec<_> = order
            .iter()
            .filter_map(|(agent, on)| on.then_some(*agent))
            .collect();
        let mut d = TestDashboard::new(120, 20);
        d.app.agent_order = order;
        d.app.new_session_agent = enabled[0];
        d.press(KeyCode::Char('O'));

        for expected in enabled.iter().skip(1).chain(enabled.first()) {
            assert!(d.press_ctrl(KeyCode::Char('t')).is_none());
            let super::PickerKind::Workdir { agent, .. } = &d.app.picker.as_ref().unwrap().kind
            else {
                panic!("expected the workdir picker");
            };
            assert_eq!(agent, expected, "Ctrl-T skipped an enabled agent");
            assert!(d.render().contains(&format!("Agent {}", expected.label())));
            assert_eq!(d.app.new_session_agent, enabled[0]);
        }
    }
}

#[test]
fn worktree_paths_resolve_to_their_repo_root() {
    use crate::app::{dir_mark_key, display_basename, split_worktree};

    assert_eq!(
        split_worktree("/home/u/proj/.claude/worktrees/feature-auth"),
        ("/home/u/proj", Some("feature-auth"))
    );
    // Host-canonical `~` paths are the wire form, so they must work verbatim.
    assert_eq!(
        split_worktree("~/proj/.claude/worktrees/wt"),
        ("~/proj", Some("wt"))
    );
    // A name may contain `/` (the agent allows `feature/auth`), so the whole
    // remainder is the name rather than its first segment.
    assert_eq!(
        split_worktree("~/proj/.claude/worktrees/feature/auth"),
        ("~/proj", Some("feature/auth"))
    );
    assert_eq!(split_worktree("/home/u/proj"), ("/home/u/proj", None));
    assert_eq!(split_worktree("/home/u/proj/"), ("/home/u/proj", None));
    // The container itself is not a worktree.
    assert_eq!(
        split_worktree("/home/u/proj/.claude/worktrees"),
        ("/home/u/proj/.claude/worktrees", None)
    );

    // Every worktree of a repo shares one directory mark — the repo's.
    assert_eq!(
        dir_mark_key("~/proj/.claude/worktrees/a"),
        dir_mark_key("~/proj/.claude/worktrees/b")
    );
    assert_eq!(dir_mark_key("~/proj/.claude/worktrees/a"), "~/proj");

    // Tab titles name both halves: `feature-auth` alone doesn't say which repo.
    assert_eq!(display_basename("~/proj/.claude/worktrees/wt"), "proj@wt");
    assert_eq!(display_basename("~/proj"), "proj");
}

#[test]
fn work_tab_title_names_the_worktree_and_its_repo() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 18);
    let box_host = HostId("box".into());
    d.app.host_icons.insert(box_host.clone(), "🚀".into());
    let wt = "~/proj/.claude/worktrees/feature-auth";
    assert_eq!(
        d.app.work_tab_title(&HostId::local(), wt),
        "proj@feature-auth"
    );
    assert_eq!(
        d.app.work_tab_title(&box_host, wt),
        "[🚀] proj@feature-auth",
        "a remote worktree tab keeps both halves behind the host icon"
    );
    // Two worktrees of one repo get distinct tabs, so `w` in one can't land a
    // shell on the other's branch.
    assert_ne!(
        d.app.work_tab_title(&HostId::local(), wt),
        d.app
            .work_tab_title(&HostId::local(), "~/proj/.claude/worktrees/other")
    );
}

#[test]
fn workdir_picker_ctrl_g_arms_a_worktree_for_this_launch() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);

    // Off by default, and the footer offers the key for Claude.
    d.press(KeyCode::Char('O'));
    assert_eq!(d.app.input_mode, InputMode::Picker);
    let out = d.render();
    assert!(out.contains("Ctrl-g"), "footer should offer the key: {out}");
    assert!(!out.contains("Worktree"), "off by default: {out}");

    // Ctrl-w is readline delete-previous-word on the path input — which is why
    // the toggle isn't spelled with the obvious mnemonic. Pinned here as well
    // as in its own test, because this is the picker the collision would hit.
    for c in "/tmp/aa /tmp/bb".chars() {
        d.press(KeyCode::Char(c));
    }
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "/tmp/x".chars() {
        d.press(KeyCode::Char(c));
    }

    // Ctrl-g arms it and drops into the name field, so Enter alone commits an
    // empty name — the agent-generated case — and leaves the path untouched.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    let out = d.render();
    assert!(out.contains("Worktree"), "armed: {out}");
    assert!(out.contains("Esc cancel"), "naming: {out}");
    d.press(KeyCode::Enter);
    let out = d.render();
    assert!(
        out.contains("auto-named"),
        "empty name reads as auto: {out}"
    );

    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { worktree, cwd, .. }) => {
            assert_eq!(worktree.as_deref(), Some(""));
            assert_eq!(cwd, "/tmp/x", "naming must not disturb the path");
        }
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn workdir_picker_names_the_worktree() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.press(KeyCode::Char('O'));
    for c in "/tmp/x".chars() {
        d.press(KeyCode::Char(c));
    }

    // While naming, ordinary letters build the name rather than filtering the
    // list, and the keys that would otherwise switch agent/host are inert.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    for c in "feature-auth".chars() {
        d.press(KeyCode::Char(c));
    }
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    let out = d.render();
    assert!(out.contains("feature-auth"), "{out}");
    assert!(
        out.contains("Agent Claude"),
        "Ctrl-t must not switch agent mid-name: {out}"
    );

    d.press(KeyCode::Enter);
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { worktree, cwd, .. }) => {
            assert_eq!(worktree.as_deref(), Some("feature-auth"));
            assert_eq!(cwd, "/tmp/x");
        }
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn workdir_picker_esc_while_naming_disarms_the_worktree() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.press(KeyCode::Char('O'));
    for c in "/tmp/x".chars() {
        d.press(KeyCode::Char(c));
    }

    // Esc while naming disarms rather than closing the picker: `Ctrl-g` opened
    // the field, so Esc is how that press is taken back.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Picker, "picker stays open");
    let out = d.render();
    assert!(!out.contains("Worktree"), "disarmed: {out}");

    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { worktree, .. }) => assert_eq!(worktree, None),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn workdir_picker_hides_worktrees_for_an_agent_without_them() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.press(KeyCode::Char('O'));

    // Arm it on Claude, then switch to Codex: the request is dropped rather
    // than held invisibly, since Codex has no worktree flag to spend it on.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    assert!(d.render().contains("Worktree"));
    // Leave the name field first: while naming, Ctrl-t is deliberately inert.
    d.press(KeyCode::Enter);
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    let out = d.render();
    assert!(out.contains("Agent Codex"));
    assert!(!out.contains("Worktree"), "disarmed on switch: {out}");
    assert!(!out.contains("Ctrl-g"), "hint hidden for Codex: {out}");

    // And pressing it on Codex reports rather than silently doing nothing.
    // Asserted on the status field, not the frame: an open picker's hint ribbon
    // owns the footer row the status would otherwise paint into.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    assert_eq!(
        d.app.status_msg.as_deref(),
        Some("Codex has no worktree support")
    );
    assert!(d.app.status_is_error);

    for c in "/tmp/x".chars() {
        d.press(KeyCode::Char(c));
    }
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { worktree, .. }) => assert_eq!(worktree, None),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

// =============================================================================
// Picker chrome, and the resume picker
// =============================================================================

#[test]
fn workdir_picker_defaults_to_local_host() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);

    d.press(KeyCode::Char('O'));
    assert!(d.render().contains("Agent Claude"));
    // With only the local host configured, Ctrl-h is a harmless no-op (no
    // remote to cycle to) and the settings line names no host at all.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
    let out = d.render();
    assert!(out.contains("Agent Claude"), "{out}");
    assert!(!out.contains("Host"), "single host is left unsaid: {out}");

    for c in "/tmp/x".chars() {
        d.press(KeyCode::Char(c));
    }
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { host, .. }) => assert!(host.is_local()),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn the_workdir_picker_wears_a_bare_border() {
    // No heading and no position counter: the settings line names the agent
    // and host a launch would use, and the list says the rest. Both halves go
    // together — a lone "(1 of 12)" counts something nothing on the border
    // names.
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.press(KeyCode::Char('O'));
    let out = d.render();
    assert!(!out.contains("New Claude Session"), "{out}");
    assert!(!out.contains(" of 0)"), "no counter either: {out}");
    assert!(out.contains("Agent Claude"), "settings line stays: {out}");

    // Other pickers keep both — this is the workdir one opting out, not the
    // title going away everywhere.
    d.press(KeyCode::Esc);
    d.app
        .open_resume_picker(crate::state::HostId::local(), Vec::new());
    let out = d.render();
    assert!(out.contains("Resume Session"), "{out}");
    assert!(out.contains("(0 of 0)"), "counter kept where titled: {out}");
}

#[test]
fn resume_picker_names_the_host_it_lists() {
    use crate::agent::{AgentKind, ResumeCandidate};
    use crate::state::HostId;
    use std::time::SystemTime;

    let cand = |id: &str, cwd: &str| ResumeCandidate {
        agent: AgentKind::Claude,
        session_id: id.to_string(),
        cwd: cwd.to_string(),
        first_prompt: Some(format!("prompt for {id}")),
        custom_title: None,
        git_branch: None,
        mtime: SystemTime::UNIX_EPOCH,
    };

    // One host at a time (§9): the title states the scope, so the list is never
    // an implicit union the user has to infer.
    let mut d = TestDashboard::new(140, 14);
    d.app.open_resume_picker(
        HostId("buildbox".into()),
        vec![cand("bbbb2222", "/srv/remote-proj")],
    );
    assert_eq!(d.app.input_mode, InputMode::Picker);

    let out = d.render();
    assert!(
        out.contains("Resume Session on buildbox"),
        "picker title should name the host:\n{out}"
    );

    // The local list is titled plainly — no "local" noise in the common case.
    d.app
        .open_resume_picker(HostId::local(), vec![cand("aaaa1111", "/home/test/proj")]);
    let out = d.render();
    assert!(out.contains("Resume Session"), "missing title:\n{out}");
    assert!(
        !out.contains("on local"),
        "local host should not be named:\n{out}"
    );
}

#[test]
fn resume_picker_rejects_a_session_hidden_during_kill() {
    use crate::agent::{AgentKind, ResumeCandidate};
    use crate::backend::{Backend, RemoteBackend};
    use crate::state::HostId;
    let mut d = TestDashboard::new(140, 20);
    let host = HostId("test-host".into());
    let mut owner = LauncherState::for_test(AgentKind::Claude, SessionStatus::Idle);
    owner.session_id = Some("managed-thread".into());
    let key = owner.key();
    let backend = Backend::Remote(RemoteBackend::unconnected_for_tests(
        host.clone(),
        vec![owner],
    ));
    backend.presume_killed(&key);
    assert!(backend.list_sessions().is_empty());
    d.app.backends.push(backend);
    d.set_sessions(vec![]);
    d.app.open_resume_picker(
        host,
        vec![ResumeCandidate {
            agent: AgentKind::Claude,
            session_id: "managed-thread".into(),
            cwd: "/tmp/project".into(),
            first_prompt: None,
            custom_title: None,
            git_branch: None,
            mtime: std::time::SystemTime::UNIX_EPOCH,
        }],
    );
    assert!(
        d.press(KeyCode::Enter).is_none(),
        "hiding a row does not end its conversation ownership"
    );
    assert!(d.app.status_is_error);
}

#[test]
fn resume_picker_rejects_an_already_managed_conversation() {
    use crate::agent::{AgentKind, ResumeCandidate};
    use crate::state::HostId;
    use cm_core::agents::codex::CodexMode;

    for host in [HostId::local(), HostId("test-host".into())] {
        for (agent, mode) in AgentKind::ALL
            .iter()
            .map(|&agent| (agent, CodexMode::Native))
            .chain([(AgentKind::Codex, CodexMode::AppServer)])
        {
            for status in [
                SessionStatus::Idle,
                SessionStatus::Active,
                SessionStatus::Starting,
                SessionStatus::BackgroundActive,
            ] {
                let mut d = TestDashboard::new(140, 20);
                d.app.open_resume_picker(
                    host.clone(),
                    vec![ResumeCandidate {
                        agent,
                        session_id: "managed-thread".into(),
                        cwd: "/tmp/project".into(),
                        first_prompt: None,
                        custom_title: None,
                        git_branch: None,
                        mtime: std::time::SystemTime::UNIX_EPOCH,
                    }],
                );
                // The owner can appear after the inventory was fetched. Even a
                // detached or disconnected session still owns its conversation.
                let mut owner = LauncherState::for_test(agent, status);
                owner.host = host.clone();
                owner.codex_mode = mode;
                owner.codex_connected = Some(false);
                owner.session_id = Some("managed-thread".into());
                d.set_sessions(vec![owner]);

                assert!(
                    d.press(KeyCode::Enter).is_none(),
                    "Resume must not launch a second {agent:?} for an owned conversation"
                );
                assert!(d.app.status_is_error);
                let message = d.app.status_msg.as_deref().unwrap();
                assert!(message.contains("already managed"), "{message}");
                assert!(message.contains(agent.label()), "{message}");
                assert!(message.contains("attach or restart"), "{message}");
            }
        }
    }
}

#[test]
fn resume_picker_scopes_ownership_to_the_agent_conversation_and_host() {
    use crate::agent::{AgentKind, ResumeCandidate};
    use crate::state::HostId;

    for (candidate_agent, owner_agent, owner_host, owner_id) in [
        (
            AgentKind::Codex,
            AgentKind::Codex,
            HostId("test-host".into()),
            "saved-thread",
        ),
        (
            AgentKind::Codex,
            AgentKind::Claude,
            HostId::local(),
            "saved-thread",
        ),
        (
            AgentKind::Codex,
            AgentKind::Codex,
            HostId::local(),
            "other-thread",
        ),
        (
            AgentKind::Claude,
            AgentKind::Claude,
            HostId("test-host".into()),
            "saved-thread",
        ),
        (
            AgentKind::Claude,
            AgentKind::Codex,
            HostId::local(),
            "saved-thread",
        ),
        (
            AgentKind::Claude,
            AgentKind::Claude,
            HostId::local(),
            "other-thread",
        ),
    ] {
        let mut d = TestDashboard::new(140, 20);
        let mut owner = LauncherState::for_test(owner_agent, SessionStatus::Idle);
        owner.host = owner_host;
        owner.session_id = Some(owner_id.into());
        d.set_sessions(vec![owner]);
        d.app.open_resume_picker(
            HostId::local(),
            vec![ResumeCandidate {
                agent: candidate_agent,
                session_id: "saved-thread".into(),
                cwd: "/tmp/project".into(),
                first_prompt: None,
                custom_title: None,
                git_branch: None,
                mtime: std::time::SystemTime::UNIX_EPOCH,
            }],
        );
        assert!(matches!(
            d.press(KeyCode::Enter),
            Some(Action::ResumeSession { agent, session_id, fork: false, host, .. })
                if agent == candidate_agent && session_id == "saved-thread" && host.is_local()
        ));
    }
}

/// The picker's live settings belong to the picker, not to the dashboard's
/// footer ribbon: `Ctrl-t` has to visibly do something *inside* the popup the
/// user is looking at. The ribbon keeps the static labels only.
///
/// And they sit *above* the input, not below the list: title, settings and the
/// path being typed are the three things that decide what Enter does, so they
/// read as one block rather than being separated by a screen of list.
#[test]
fn the_workdir_picker_carries_its_agent_on_its_own_status_line() {
    let mut d = TestDashboard::new(120, 20);
    d.press(KeyCode::Char('O'));
    let out = d.render();
    let line_of = |needle: &str| {
        out.lines()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} line in the popup:\n{out}"))
    };
    let settings = line_of("Agent");
    assert!(
        out.lines().nth(settings).unwrap().contains("Claude"),
        "{out}"
    );
    assert!(
        settings < line_of("Type a path"),
        "settings belong above the input:\n{out}"
    );
    // The value moved off the bottom bar; only the key label is left there.
    let bar = out.lines().last().unwrap();
    assert!(bar.contains("Ctrl-o"), "{bar}");
    assert!(
        !bar.contains("Claude"),
        "the bar must not carry the value: {bar}"
    );

    // Keeping a selection rewrites that line, not the bar.
    d.press_ctrl(KeyCode::Char('o'));
    d.press(KeyCode::Char('w'));
    d.press(KeyCode::Enter);
    let out = d.render();
    assert!(
        out.lines()
            .any(|l| l.contains("Agent") && l.contains("Codex")),
        "status line should follow the selected agent:\n{out}"
    );
}

/// The settings line and the path input are two different kinds of thing — one
/// is toggled with chords, the other typed into — so a rule divides them. It
/// spans the popup's full width and meets the side borders, which is what keeps
/// it reading as part of the frame instead of a stray dash.
#[test]
fn a_rule_divides_the_pickers_settings_from_its_input() {
    let mut d = TestDashboard::new(120, 20);
    d.press(KeyCode::Char('O'));
    let out = d.render();
    let line_of = |needle: &str| {
        out.lines()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} line in the popup:\n{out}"))
    };
    let rule = line_of("\u{251c}");
    assert!(
        line_of("Agent") < rule && rule < line_of("Type a path"),
        "the rule belongs between the settings and the input:\n{out}"
    );
    let row = out.lines().nth(rule).unwrap();
    assert!(
        row.contains("\u{2524}") && row.contains("\u{2500}\u{2500}"),
        "the rule should run edge to edge with tees:\n{row}"
    );
}

/// A remote resume list is an ssh round trip, so the popup opens before it and
/// says so. Without this the whole UI froze until the host answered — worst on
/// the `Ctrl-h` host switch, which read as a hang.
#[test]
fn the_resume_picker_opens_before_its_list_arrives() {
    use crate::agent::{AgentKind, ResumeCandidate};
    use crate::state::HostId;
    use std::time::SystemTime;

    let mut d = TestDashboard::new(140, 20);
    d.app
        .open_resume_picker(HostId("buildbox".into()), Vec::new());
    d.app.set_picker_loading(true);
    let out = d.render();
    assert!(out.contains("Resume Session on buildbox"), "{out}");
    assert!(out.contains("Loading…"), "no pending message:\n{out}");
    assert!(
        out.lines()
            .any(|l| l.contains("Host") && l.contains("buildbox")),
        "status line should name the host being loaded:\n{out}"
    );

    // The arriving list replaces both.
    d.app.reseed_resume_picker(
        HostId("buildbox".into()),
        vec![ResumeCandidate {
            agent: AgentKind::Claude,
            session_id: "bbbb2222".into(),
            cwd: "/srv/remote-proj".into(),
            first_prompt: Some("fix the thing".into()),
            custom_title: None,
            git_branch: None,
            mtime: SystemTime::UNIX_EPOCH,
        }],
    );
    d.app.set_picker_loading(false);
    let out = d.render();
    assert!(!out.contains("Loading…"), "{out}");
    assert!(out.contains("fix the thing"), "{out}");
}

/// A 2-cell table emoji whose first cell sits just left of the resume picker
/// still paints into the overlay's left border — the buffer keeps the glyph at
/// width 2, and the terminal (plus `WideGlyphBackend`) draws it *after* the
/// frame. Blanking that cell is what keeps the border intact.
#[test]
fn a_table_emoji_does_not_paint_over_the_resume_picker_border() {
    use super::format::centered_rect;
    use ratatui::layout::Rect;
    use unicode_width::UnicodeWidthStr;

    // Resume picker is 80% of the body. 190 cells puts its left edge on the
    // second cell of the workdir slot — the geometry in the screenshot.
    const WIDTH: u16 = 190;
    let mut d = TestDashboard::new(WIDTH, 30);
    d.app.panels_initialized = true;
    d.app.detail_visible = false;
    d.set_sessions(vec![
        session(1, "/home/test/alpha", SessionStatus::Idle),
        session(2, "/home/test/beta", SessionStatus::Starting),
        session(3, "/home/test/gamma", SessionStatus::Active),
    ]);
    for cwd in ["/home/test/alpha", "/home/test/beta", "/home/test/gamma"] {
        d.app.directory_marks.insert(
            cwd.to_string(),
            super::DirectoryMark {
                icon: "🐱".into(),
                color: "red".into(),
            },
        );
    }
    d.render();

    let body = Rect::new(0, 2, WIDTH, 27);
    let popup = centered_rect(80, 80, body);
    assert!(popup.x > 0, "picker must have a left neighbour: {popup:?}");
    let buf = d.terminal.backend().buffer();
    let straddled: Vec<u16> = (popup.y..popup.bottom())
        .filter(|&y| buf[(popup.x - 1, y)].symbol().width() > 1)
        .collect();
    assert!(
        !straddled.is_empty(),
        "test geometry must place a table emoji under the overlay edge (popup.x={}):\n{}",
        popup.x,
        buffer_to_string(buf),
    );

    d.app
        .open_resume_picker(crate::state::HostId::local(), Vec::new());
    d.render();
    let buf = d.terminal.backend().buffer();
    for y in straddled {
        let left = buf[(popup.x - 1, y)].symbol();
        assert!(
            left.width() <= 1,
            "row {y}: {left:?} still straddles the picker border at x={}:\n{}",
            popup.x,
            buffer_to_string(buf),
        );
    }
}

// =============================================================================
// Resolving a session to its local window
// =============================================================================

#[test]
fn enter_on_running_remote_session_emits_attach() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/srv/proj", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-claude-42-1".into());
    d.set_sessions(vec![s]);

    // We aren't attached to it yet → Enter attaches (spawns the ssh window).
    match d.press(KeyCode::Enter) {
        Some(Action::AttachRemoteRunning {
            host, pool_session, ..
        }) => {
            assert_eq!(host, HostId("box".into()));
            assert_eq!(pool_session, "cm-claude-42-1");
        }
        other => panic!("expected AttachRemoteRunning, got {other:?}"),
    }
}

#[test]
fn selected_window_id_resolves_bound_remote_window() {
    use crate::state::HostId;
    use crate::terminal::WindowId;
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/srv/p", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-1".into());
    s.window_id = None; // a pooled launcher has no kitty window of its own
    d.set_sessions(vec![s]);

    // Not attached yet → no local window to preview/focus.
    assert_eq!(d.app.selected_window_id(), None);
    // After attaching (binding recorded), it resolves the attach window so
    // preview / move-to-tab / focus act on the right window.
    d.app.record_window_binding(
        HostId("box".into()),
        "cm-1".into(),
        WindowId::from(777u64),
        "attempt",
    );
    assert_eq!(d.app.selected_window_id(), Some(WindowId::from(777u64)));
}

#[test]
fn window_lookups_route_a_bound_remote_attach_window() {
    // Every `s.window_id` reader now goes through `window_id_for_session` (the
    // single choke point — §6), so an *attached* remote session
    // resolves to its local `ssh attach` window everywhere, not just for
    // `selected_window_id`. A pooled launcher has no kitty window of its own, so
    // before attaching these all see nothing.
    use crate::state::HostId;
    use crate::terminal::WindowId;
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/srv/p", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-1".into());
    s.window_id = None;
    d.set_sessions(vec![s]);

    // Unattached: no local window resolves for tab resolution or focus.
    // (`focus_visible_by_index` now *attaches* an unattached remote — like
    // Enter — rather than no-op, so `selected_window_id` is the pure
    // window-resolution proxy here; the attach path is pinned separately.)
    assert!(d.app.selected_window_id().is_none());
    assert!(d.app.unresolved_local_tab_windows().is_empty());

    // Attached: the bound window flows through every resolver.
    let attach = WindowId::from(777u64);
    d.app.record_window_binding(
        HostId("box".into()),
        "cm-1".into(),
        attach.clone(),
        "attempt",
    );
    match d.app.focus_visible_by_index(0) {
        Some(Action::FocusWindow(w)) => assert_eq!(w, attach),
        other => panic!("expected FocusWindow({attach:?}), got {other:?}"),
    }
    assert_eq!(d.app.unresolved_local_tab_windows(), vec![attach]);
}

#[test]
fn hand_launched_session_resolves_via_window_id_fallback() {
    use crate::terminal::WindowId;
    // A session launched directly (`miao launch claude`, not via the dashboard)
    // carries no launch_id; its launcher self-reported window_id. With no binding,
    // the resolver falls back to that field so preview/focus still work (§6).
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/home/test/a", SessionStatus::Idle);
    s.launch_id = None; // hand-launched — set_sessions seeds no binding
    s.window_id = Some(WindowId::from(555u64));
    d.set_sessions(vec![s]);
    assert!(d.app.window_bindings.is_empty());
    assert_eq!(d.app.selected_window_id(), Some(WindowId::from(555u64)));
}

#[test]
fn dashboard_spawned_session_resolves_only_via_binding() {
    use crate::state::HostId;
    use crate::terminal::WindowId;
    // A dashboard-spawned local session carries a launch_id; it resolves *only*
    // through the recorded binding (§6) and never reads a stale window_id.
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/home/test/a", SessionStatus::Idle);
    s.launch_id = Some("L-7".into());
    s.window_id = Some(WindowId::from(111u64)); // stale; must be ignored
    d.app.sessions = vec![s]; // bypass set_sessions: no binding recorded yet
    d.app.table_state.select(Some(0));
    // launch_id present + no binding → None, NOT the stale 111.
    assert_eq!(d.app.selected_window_id(), None);

    // Recording the binding (as the spawn path does) makes it resolve.
    d.app.record_window_binding(
        HostId::local(),
        "L-7".into(),
        WindowId::from(900u64),
        "attempt",
    );
    assert_eq!(d.app.selected_window_id(), Some(WindowId::from(900u64)));
}

/// The pid a teardown waits on before closing a window must be one *this*
/// machine's process table can answer for, and only an unpooled session's is:
/// such a session is its window, so `launcher_pid` is the process running in it.
///
/// The three `None` cases are the point. A pooled session's window runs an attach
/// client and its `launcher_pid` lives in the pool's namespace — which on this
/// machine is this very process table, so the number would resolve to a live
/// local process that has nothing to do with the row. That holds whether the
/// *host* is pooled (pooled-localhost) or not: a direct-local dashboard lists
/// the pooled sessions its own daemon holds for a remote client, and each of
/// those carries a launcher pid this table can answer for and must not be asked
/// about. A row whose host has left the config resolves to no backend at all,
/// and that must read as "no pid" rather than fall through to the unpooled
/// answer, for exactly the same reason.
#[test]
fn only_an_unpooled_session_offers_a_pid_to_wait_on() {
    let d = TestDashboard::new(100, 10);
    let s = session(4242, "/tmp/p", SessionStatus::Idle);

    // Local (unpooled): the window runs the launcher, so its pid is the answer.
    assert_eq!(d.app.window_process_pid(&s), Some(4242));

    // Same host, same unpooled backend — but the *row* is in this machine's
    // pool, so its window runs an attach client and the pid names the pooled
    // launcher instead.
    let pooled = LauncherState {
        pool_session: Some("cm-claude-9-1".into()),
        ..s.clone()
    };
    assert_eq!(d.app.window_process_pid(&pooled), None);

    // A host with no backend behind it yields nothing to wait on, so the caller
    // closes the window the way it always did.
    let orphan = LauncherState {
        host: crate::state::HostId("since-removed".into()),
        ..s.clone()
    };
    assert_eq!(d.app.window_process_pid(&orphan), None);
}

/// A pooled session on **this** machine is attachable from a dashboard whose own
/// backend pools nothing — the case a laptop's remote client creates by
/// launching into this host's daemon while the seat runs direct-local.
///
/// Nothing about the row is remote: `Enter` attaches it, `D` detaches it, and
/// the help list offers both. All three used to key on the host's `pooled`
/// capability, which for this backend is (correctly) `false` — the answer to a
/// question about the *host*, wrongly spent on a question about the *row*.
#[test]
fn a_pooled_row_on_an_unpooled_host_still_attaches_and_detaches() {
    use crate::state::HostId;
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let mut s = session(7, "/home/miao/proj", SessionStatus::Idle);
    s.pool_session = Some("cm-claude-9-1".into());
    s.window_id = None;
    d.set_sessions(vec![s]);
    assert_eq!(d.app.backends[0].host_id(), HostId::local());
    assert!(
        !d.app.backends[0].capabilities().pooled,
        "the point of the case: this host does not pool its own sessions"
    );

    // Detached tier, so `Enter` attaches rather than focusing nothing.
    assert!(d.app.is_detached_row(&d.app.sessions[0]));
    match d.press(KeyCode::Enter) {
        Some(Action::AttachRemoteRunning {
            host,
            pool_session,
            force,
        }) => {
            assert_eq!(host, HostId::local());
            assert_eq!(pool_session, "cm-claude-9-1");
            assert!(!force, "nobody is holding it, so this is not a steal");
        }
        other => panic!("expected AttachRemoteRunning, got {other:?}"),
    }

    // With a window bound, `D` gives the pooled session back instead of
    // reporting that this host has nothing to detach.
    d.app.record_window_binding(
        HostId::local(),
        "cm-claude-9-1".into(),
        WindowId::from(900u64),
        "attempt",
    );
    assert!(
        d.app.has_pooled_windows(),
        "a missing wrapper report needs a snapshot backstop"
    );
    match d.press(KeyCode::Char('D')) {
        Some(Action::DetachRemote {
            host,
            token,
            window_id,
        }) => {
            assert_eq!(host, HostId::local());
            assert_eq!(token, "cm-claude-9-1");
            assert_eq!(window_id, WindowId::from(900u64));
        }
        other => panic!("expected DetachRemote, got {other:?}"),
    }

    // And the keys are listed, so they are discoverable at all.
    assert!(d.app.pooling_in_play());
}

/// The other half of the same gate: with nothing pooled in sight the pool-only
/// keys stay hidden, which is what `pooling_in_play` is asked for.
#[test]
fn an_all_unpooled_dashboard_offers_no_pool_keys() {
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![session(7, "/home/miao/proj", SessionStatus::Idle)]);
    assert!(!d.app.pooling_in_play());
}

/// The host glyph shares the workdir-icon column rather than holding a Host
/// column of its own — `<host><workdir>`, and no `Host` header anywhere. Both
/// halves are fixed slots, so the column is the same width whether or not a row
/// has a host glyph: nothing to its right may move as hosts connect.
///
/// A row in **another terminal instance** claims no host slot of its own. It
/// used to, and that glyph is gone: two dashboards in two terminals at once is
/// rare, and paying for it in every row's icon column cost more than it said —
/// the more so because the glyph was the column's one non-emoji and drew as a
/// missing-glyph box on Ghostty. Dimming and the detail panel carry the state
/// now, so this pins that the slot is left blank exactly like a local row's.
#[test]
fn the_host_glyph_shares_the_workdir_icon_column() {
    let mut d = TestDashboard::new(140, 12);
    d.app.terminal_identity = Some("kitty:me".into());
    let mut foreign = session(1, "/home/test/elsewhere", SessionStatus::Idle);
    foreign.terminal = Some("zellij:other".into());
    let mine = session(2, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![foreign, mine]);

    let out = d.render();
    assert!(
        !out.contains("Host"),
        "the Host column should be gone:\n{out}"
    );
    // No divider between the halves. Everything left of the name is the row's
    // icon cell — the detail panel's own border lives well to the right of it.
    use unicode_width::UnicodeWidthStr;
    let icons = |name: &str| {
        let line = out
            .lines()
            .find(|l| l.contains(name) && l.contains("Idle"))
            .unwrap_or_else(|| panic!("no {name} row:\n{out}"));
        line.split(name).next().unwrap().to_string()
    };
    let foreign_icons = icons("session-1");
    let plain_icons = icons("session-2");
    // Both rows are on this machine, so both leave the host slot blank: the
    // only glyph in either icon cell is its own workdir mark. Counted rather
    // than compared verbatim, since the two rows differ by the cursor and by
    // which mark their cwd hashes to.
    for (label, cell) in [("foreign", &foreign_icons), ("local", &plain_icons)] {
        let glyphs = cell
            .split("Idle")
            .nth(1)
            .unwrap_or_else(|| panic!("no status on the {label} row:\n{out}"))
            .chars()
            .filter(|c| !c.is_whitespace())
            .count();
        assert_eq!(glyphs, 1, "the {label} row's icon cell:\n{out}");
    }
    for cell in [&foreign_icons, &plain_icons] {
        assert!(
            !cell.contains('\u{2502}'),
            "the halves are adjacent, no divider: {cell:?}"
        );
    }
    // The blank host slot is reserved, not closed up: both rows put their
    // workdir icon at the same column, which is the whole point of the fixed
    // slots. Measured in cells, since the glyphs either side differ in width.
    assert_eq!(
        foreign_icons.width(),
        plain_icons.width(),
        "a row with no host glyph must still reserve its slot:\n{out}"
    );
}

// =============================================================================
// Foreign-terminal rows
// =============================================================================

#[test]
fn foreign_terminal_row_is_window_inert() {
    use crate::state::HostId;
    use crate::terminal::WindowId;
    // A local row stamped with a terminal instance other than the dashboard's own
    // resolves to no window — its (overlapping) id belongs to a foreign namespace.
    let mut d = TestDashboard::new(120, 10);
    d.app.terminal_identity = Some("kitty:me".into());

    // Token-bearing (dashboard-spawned) foreign row: even a matching binding is
    // ignored.
    let mut spawned = session(1, "/home/test/a", SessionStatus::Idle);
    spawned.launch_id = Some("L-1".into());
    spawned.window_id = None;
    spawned.terminal = Some("zellij:other".into());
    d.app.record_window_binding(
        HostId::local(),
        "L-1".into(),
        WindowId::from(900u64),
        "attempt",
    );

    // Token-less (hand-launched) foreign row: its self-reported window_id is a
    // foreign id and must not be driven.
    let mut hand = session(2, "/home/test/b", SessionStatus::Idle);
    hand.launch_id = None;
    hand.window_id = Some(WindowId::from(555u64));
    hand.terminal = Some("zellij:other".into());

    // Same-terminal row: still resolves via its binding.
    let mut mine = session(3, "/home/test/c", SessionStatus::Idle);
    mine.launch_id = Some("L-3".into());
    mine.window_id = None;
    mine.terminal = Some("kitty:me".into());

    // Terminal-less row: keeps today's self-report behavior.
    let mut legacy = session(4, "/home/test/d", SessionStatus::Idle);
    legacy.launch_id = None;
    legacy.window_id = Some(WindowId::from(444u64));
    legacy.terminal = None;

    assert_eq!(
        d.app.foreign_terminal(&spawned).as_deref(),
        Some("zellij:other")
    );
    assert_eq!(d.app.window_id_for_session(&spawned), None);
    assert_eq!(d.app.window_id_for_session(&hand), None);

    d.app.record_window_binding(
        HostId::local(),
        "L-3".into(),
        WindowId::from(300u64),
        "attempt",
    );
    assert!(d.app.foreign_terminal(&mine).is_none());
    assert_eq!(
        d.app.window_id_for_session(&mine),
        Some(WindowId::from(300u64))
    );
    assert!(d.app.foreign_terminal(&legacy).is_none());
    assert_eq!(
        d.app.window_id_for_session(&legacy),
        Some(WindowId::from(444u64))
    );
}

#[test]
fn seed_preserves_foreign_binding_through_rewrite() {
    let _guard = bindings_file_guard();
    use crate::state::{HostId, WindowBinding};
    use crate::terminal::WindowId;
    // A persisted binding from another terminal instance is held inert (never in
    // the resolved map) yet carried through every rewrite verbatim, so switching
    // back to that terminal still finds the session's window.
    let live_pid = std::process::id();
    let mut d = TestDashboard::new(120, 10);
    let _ = std::fs::create_dir_all(crate::state::state_dir());
    d.app.terminal_identity = Some("kitty:me".into());

    let entries = vec![
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(100u64),
            host: HostId::local().0,
            launcher_pid: live_pid,
            token: "L-mine".into(),
            terminal: Some("kitty:me".into()),
        },
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(200u64),
            host: HostId::local().0,
            launcher_pid: live_pid,
            token: "L-foreign".into(),
            terminal: Some("zellij:other".into()),
        },
    ];
    d.app.seed_window_bindings(entries);
    // The foreign entry stays out of the resolved map; only the mine one is in it.
    assert_eq!(d.app.window_bindings.len(), 1);
    assert_eq!(d.app.foreign_bindings.len(), 1);

    // With no live rows, the rewrite still re-emits the foreign binding verbatim.
    d.app.sessions = Vec::new();
    d.app.write_window_bindings_file();
    let on_disk: Vec<WindowBinding> =
        crate::state::read_json(&crate::state::window_bindings_path()).unwrap();
    assert!(
        on_disk
            .iter()
            .any(|b| b.token == "L-foreign" && b.terminal.as_deref() == Some("zellij:other")),
        "foreign binding must survive the rewrite: {on_disk:?}"
    );
}

#[test]
fn prune_leaves_foreign_binding_intact() {
    let _guard = bindings_file_guard();
    use crate::state::{HostId, WindowBinding};
    use crate::terminal::WindowId;
    use std::collections::HashSet;
    // Pruning against a live snapshot only validates same-terminal bindings; a
    // foreign one is never looked at, so it survives a snapshot that lacks it.
    let mut d = TestDashboard::new(120, 10);
    let _ = std::fs::create_dir_all(crate::state::state_dir());
    d.app.terminal_identity = Some("kitty:me".into());

    let entries = vec![
        // A same-terminal remote attach binding (prune-eligible).
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(700u64),
            host: "box".into(),
            launcher_pid: 2_000_000_000,
            token: "pool-1".into(),
            terminal: Some("kitty:me".into()),
        },
        // A foreign local binding carried for persistence.
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(200u64),
            host: HostId::local().0,
            launcher_pid: std::process::id(),
            token: "L-foreign".into(),
            terminal: Some("zellij:other".into()),
        },
    ];
    d.app.seed_window_bindings(entries);
    assert_eq!(d.app.window_bindings.len(), 1);
    assert_eq!(d.app.foreign_bindings.len(), 1);

    // Empty live set: the remote mine binding detaches; the foreign one is inert.
    let dropped = d.app.prune_detached_sessions(&HashSet::new());
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].token, "pool-1");
    assert!(d.app.window_bindings.is_empty());
    assert_eq!(d.app.foreign_bindings.len(), 1);

    // The rewrite still carries the foreign binding.
    d.app.sessions = Vec::new();
    d.app.write_window_bindings_file();
    let on_disk: Vec<WindowBinding> =
        crate::state::read_json(&crate::state::window_bindings_path()).unwrap();
    assert_eq!(on_disk.len(), 1);
    assert_eq!(on_disk[0].token, "L-foreign");
}

#[test]
fn reap_skips_foreign_terminal_row() {
    use crate::state::HostId;
    use crate::terminal::WindowId;
    // A departed local row that lives in another terminal instance is never
    // reaped: closing its overlapping id through this backend would mis-target.
    let mut d = TestDashboard::new(120, 10);
    d.app.capabilities.floating_sessions = true;
    d.app.terminal_identity = Some("kitty:me".into());

    let mut s = session(1, "/home/test/a", SessionStatus::Idle);
    s.launch_id = Some("L-1".into());
    s.window_id = None;
    s.terminal = Some("zellij:other".into());
    d.app.record_window_binding(
        HostId::local(),
        "L-1".into(),
        WindowId::from(900u64),
        "attempt",
    );
    // `s` is absent from the (empty) live session set, so it counts as departed.
    assert!(d.app.sessions.is_empty());
    assert!(
        d.app
            .reap_departed_windows(std::slice::from_ref(&s))
            .is_empty()
    );
}

#[test]
fn enter_on_foreign_terminal_row_reports_it() {
    // Enter (focus) on a foreign row sets an explanatory status instead of a
    // generic no-op; `X` (kill) stays available since it signals by pid.
    let mut d = TestDashboard::new(120, 10);
    d.app.terminal_identity = Some("kitty:me".into());
    let mut s = session(1, "/home/test/a", SessionStatus::Idle);
    s.terminal = Some("zellij:other".into());
    d.set_sessions(vec![s]);

    assert!(d.press(KeyCode::Enter).is_none());
    assert!(d.app.status_is_error);
    assert!(
        d.app
            .status_msg
            .as_deref()
            .unwrap_or_default()
            .contains("zellij:other"),
        "status should name the foreign terminal: {:?}",
        d.app.status_msg
    );
}

// =============================================================================
// The window-bindings file
// =============================================================================

#[test]
fn window_bindings_file_round_trips_through_seed() {
    let _guard = bindings_file_guard();
    use crate::state::HostId;
    use crate::terminal::WindowId;
    // The reload writes window-bindings.json; a restarted dashboard seeds from it
    // and re-resolves a live local session by its launch_id (§6 recovery), plus
    // a remote session by its pool_session. It is no longer the only test to
    // touch the shared window-bindings.json file, hence `bindings_file_guard`.
    // The state dir is only created below, after the first TestDashboard::new
    // redirects `state_dir()` into a per-process tempdir — creating it before
    // the redirect would make the wrong dir and the atomic write would silently
    // fail.
    let pid = std::process::id(); // a live pid so the seed keeps the local entry
    let mut s = session(pid, "/home/test/a", SessionStatus::Idle);
    s.launch_id = Some("L-rt".into());
    s.window_id = None;

    // A remote session whose launcher pid lives on another host — represented
    // here by a pid that is never alive locally, so the local-process liveness
    // gate would (wrongly) drop it. Its window must still resolve after a seed,
    // else a restarted dashboard re-attaches a second terminal to a pool session
    // that already has one ("already has a terminal attached").
    let remote_dead_pid = 2_000_000_000u32; // above any real pid_max on either OS
    assert!(!crate::state::is_process_alive(remote_dead_pid));
    let mut sr = session(remote_dead_pid, "/srv/proj", SessionStatus::Idle);
    sr.host = HostId("box".into());
    sr.pool_session = Some("cm-claude-999-2".into());
    sr.window_id = None;

    // First dashboard: record both spawn bindings and write the projection. The
    // redirect fires inside `new`, so create the (redirected) state dir after it.
    let mut d1 = TestDashboard::new(120, 10);
    let _ = std::fs::create_dir_all(crate::state::state_dir());
    d1.app.sessions = vec![s.clone(), sr.clone()];
    d1.app.record_window_binding(
        HostId::local(),
        "L-rt".into(),
        WindowId::from(424u64),
        "attempt",
    );
    d1.app.record_window_binding(
        HostId("box".into()),
        "cm-claude-999-2".into(),
        WindowId::from(777u64),
        "attempt",
    );
    d1.app.write_window_bindings_file();

    // Second dashboard starts with empty bindings, seeds from disk, and resolves
    // each row through its own binding (order-independent — two rows would make
    // a selection-index assertion ambiguous).
    let mut d2 = TestDashboard::new(120, 10);
    d2.app.sessions = vec![s.clone(), sr.clone()];
    assert!(d2.app.window_bindings.is_empty());
    d2.app.seed_window_bindings_from_disk();
    // Local binding resolves (live pid).
    assert_eq!(
        d2.app.window_id_for_session(&s),
        Some(WindowId::from(424u64))
    );
    assert_eq!(
        d2.app
            .window_bindings
            .attach_id_for(&sr.host, "cm-claude-999-2"),
        Some("attempt")
    );
    // The remote binding survives the seed despite its pid being dead locally.
    assert_eq!(
        d2.app.window_id_for_session(&sr),
        Some(WindowId::from(777u64))
    );
}

// =============================================================================
// Detached rows: how they sort and draw
// =============================================================================

/// A remote row with no pool session is one this dashboard can neither attach
/// nor act on, so it never reaches the list at all (§9). The hosts panel's
/// session count keeps it countable; the host's own dashboard is its surface.
#[test]
fn remote_session_without_pool_name_is_hidden() {
    use crate::state::HostId;
    let d = TestDashboard::new(120, 10);
    let mut s = session(1, "/srv/proj", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = None; // spawned into the server's own zellij, not the pool

    // A session on *this* machine is always actionable, whatever it carries.
    let local = session(2, "/home/test/here", SessionStatus::Idle);
    assert!(d.app.is_actionable_row(&local));
    assert!(!d.app.is_actionable_row(&s));
}

/// A pooled session with no window on this screen sinks below plain idle — it's
/// running somewhere else, so it shouldn't compete for the eye with what's in
/// front of you (§9).
#[test]
fn detached_rows_sink_below_plain_idle() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut detached = session(1, "/srv/away", SessionStatus::Idle);
    detached.host = HostId("box".into());
    detached.pool_session = Some("cm-away".into()); // pooled, but unbound
    let here = session(2, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![detached, here]);

    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(order, vec![2, 1], "the detached row should sort last");
}

/// …and it *reads* as background too. The sort tier alone only helps once you
/// know the ordering rule; dimming the whole row says "running elsewhere"
/// where the eye already is. The override glyph is a couple of cells at the far
/// left and was carrying that on its own.
#[test]
fn a_detached_row_draws_dim() {
    use crate::state::HostId;
    use ratatui::style::Modifier;
    let mut d = TestDashboard::new(120, 12);
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = HostId("box".into());
    away.pool_session = Some("cm-away".into()); // pooled, but unbound
    let here = session(2, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![away, here]);
    d.render();

    let buf = d.terminal.backend().buffer();
    let dim_at = |needle: &str| {
        let (x, y) = find_cell(buf, needle).unwrap_or_else(|| panic!("{needle} not drawn"));
        buf[(x, y)].style().add_modifier.contains(Modifier::DIM)
    };
    assert!(dim_at("session-1"), "the detached row must draw dim");
    assert!(
        !dim_at("session-2"),
        "a row with a window here must keep full brightness"
    );
}

// =============================================================================
// Host upgrades, and the restore they owe
// =============================================================================

/// The two refusals the server upgrade owes the user, and the one case it lets
/// through.
///
/// Both come from the same fact: the upgrade ends every session in its pool and
/// brings each one back as a window *here*. A session that isn't resting would
/// lose work to that, and one another terminal holds would be taken from
/// whoever is using it rather than handed back.
#[test]
fn an_upgrade_refuses_a_busy_host_and_one_held_by_another_client() {
    use crate::state::HostId;
    let host = HostId("box".into());
    let pooled = |pid: u32, status: SessionStatus, attached: Option<bool>| {
        let mut s = session(pid, "/srv/work", status);
        s.host = HostId("box".into());
        s.pool_session = Some(format!("cm-{pid}"));
        s.attached = attached;
        // A pooled row's window binding is keyed on the pool name, not the
        // launch id a local row carries; leaving that behind is what makes
        // `detached_kind` see these as detached at all.
        s.launch_id = None;
        s.window_id = None;
        s
    };

    // Everything idle and nobody else attached: the upgrade may proceed.
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![
        pooled(1, SessionStatus::Idle, Some(false)),
        pooled(2, SessionStatus::Compacted, None),
    ]);
    assert_eq!(d.app.upgrade_blocker(&host), None);
    // …and both are on the restore list, detached or not — every session comes
    // back as a window, which is exactly why a held one is refused below.
    assert_eq!(d.app.upgrade_restore_list(&host).len(), 2);

    // A session that isn't resting blocks it. Note `WaitingForApproval` is at
    // rest by `SessionStatus::is_busy`'s narrower test and must still block:
    // restarting a session sitting on a permission prompt loses the prompt.
    for status in [
        SessionStatus::Active,
        SessionStatus::Starting,
        SessionStatus::WaitingForApproval,
    ] {
        let mut d = TestDashboard::new(120, 12);
        d.set_sessions(vec![
            pooled(1, SessionStatus::Idle, Some(false)),
            pooled(2, status.clone(), Some(false)),
        ]);
        let why = d
            .app
            .upgrade_blocker(&host)
            .unwrap_or_else(|| panic!("{status:?} must block"));
        assert!(why.contains("not idle"), "{status:?} said: {why}");
    }

    // A parked server and a session blocked on a human review do *not*: the
    // agent's turn ended in both, so there is no work in flight to lose, and
    // refusing left a host un-upgradeable over a shell the user had already
    // walked away from.
    for status in [SessionStatus::Idle, SessionStatus::Idle] {
        let mut d = TestDashboard::new(120, 12);
        d.set_sessions(vec![
            pooled(1, SessionStatus::Idle, Some(false)),
            pooled(2, status.clone(), Some(false)),
        ]);
        assert_eq!(
            d.app.upgrade_blocker(&host),
            None,
            "{status:?} must not block an upgrade"
        );
        // …and both still come back afterwards.
        assert_eq!(d.app.upgrade_restore_list(&host).len(), 2);
    }

    // A session another terminal is attached to blocks it too, even idle.
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![
        pooled(1, SessionStatus::Idle, Some(false)),
        pooled(2, SessionStatus::Idle, Some(true)),
    ]);
    let why = d.app.upgrade_blocker(&host).expect("held row blocks");
    assert!(why.contains("another terminal"), "{why}");

    // An unreadable attached bit is not evidence of a second client — the same
    // rule the detached glyph follows.
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![pooled(1, SessionStatus::Idle, None)]);
    assert_eq!(d.app.upgrade_blocker(&host), None);

    // A host with nothing on it upgrades freely, and owes nothing back.
    let d = TestDashboard::new(120, 12);
    assert_eq!(d.app.upgrade_blocker(&host), None);
    assert!(d.app.upgrade_restore_list(&host).is_empty());
}

#[test]
fn miao_server_upgrade_only_considers_sessions_in_its_own_pool() {
    use crate::state::HostId;

    let host = HostId("box".into());
    let row = |pid, pool: Option<&str>, status, attached| LauncherState {
        host: host.clone(),
        pool_session: pool.map(str::to_owned),
        attached: Some(attached),
        launch_id: None,
        window_id: None,
        ..session(pid, "~/work", status)
    };
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![
        row(1, Some("cm-1"), SessionStatus::Idle, false),
        // Tower assigns synthetic keys in the high half of the pid space.
        row(0x8000_0001, Some("tower-1"), SessionStatus::Active, true),
        row(0x8000_0002, Some("tower-2"), SessionStatus::Idle, true),
        // The host also reports launchers started outside either pool.
        row(2, None, SessionStatus::Active, false),
    ]);

    assert_eq!(d.app.upgrade_blocker(&host), None);
    let restores = d.app.upgrade_restore_list(&host);
    assert_eq!(
        restores
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["sess-1"]
    );
}

#[test]
fn miao_server_upgrade_preserves_a_tower_attach_window() {
    use crate::state::HostId;

    let host = HostId("box".into());
    let tower = LauncherState {
        host: host.clone(),
        pool_session: Some("tower-1".to_owned()),
        window_id: None,
        ..session(0x8000_0001, "~/work", SessionStatus::Idle)
    };
    let mut d = TestDashboard::new(120, 12);
    d.app.capabilities.floating_sessions = true;
    let window = WindowId::from(777u64);
    d.app
        .record_window_binding(host.clone(), "tower-1".into(), window.clone(), "attach");
    // Suspending a host during the upgrade removes its backend until it redials.
    d.app.upgrading.insert(host);
    assert!(
        d.app
            .reap_departed_windows(std::slice::from_ref(&tower))
            .is_empty()
    );
    assert_eq!(d.app.window_id_for_session(&tower), Some(window));
}

/// The two things standing between a restore and a duplicated session, both
/// arrived at from the same upgrade that showed them missing: a host is judged
/// only once it has *said* what it is running, and a spec it is already running
/// is dropped rather than resumed.
///
/// `Connected` is stored the moment the socket answers, a round trip before the
/// snapshot — so the first assert is not a corner case but the ordinary shape of
/// a reconnect, and a restore fired there resumes against an empty mirror. The
/// second is the belt: a session the stop failed to end would otherwise be
/// forked into two live agents writing one transcript.
#[test]
fn a_restore_waits_for_the_hosts_account_and_skips_what_survived() {
    use super::RestoreSpec;
    use crate::backend::{Backend, ConnState, RemoteBackend};
    use crate::state::HostId;
    let host = HostId("box".into());
    let spec = |sid: &str| RestoreSpec {
        agent: crate::agent::AgentKind::Claude,
        cwd: "~/work".to_string(),
        session_id: sid.to_string(),
    };

    let mut d = TestDashboard::new(120, 12);
    let remote = RemoteBackend::unconnected_for_tests(host.clone(), Vec::new());
    // The socket answered; the handshake and subscribe have not come back.
    remote.simulate_link_for_tests(ConnState::Connected, false);
    d.app.backends.push(Backend::Remote(remote));
    d.app
        .upgrade_restores
        .insert(host.clone(), vec![spec("s1"), spec("s2")]);
    assert!(
        d.app.hosts_ready_to_restore().is_empty(),
        "a host that has reported nothing yet is not ready"
    );

    // The snapshot lands, and it still carries one of the sessions the stop was
    // supposed to end.
    let Backend::Remote(b) = &d.app.backends[1] else {
        unreachable!("just pushed a remote backend")
    };
    b.simulate_link_for_tests(ConnState::Connected, true);
    assert_eq!(d.app.hosts_ready_to_restore(), vec![host.clone()]);

    let mut survivor = session(1, "~/work", SessionStatus::Idle);
    survivor.host = host.clone();
    survivor.session_id = Some("s1".to_string());
    survivor.pool_session = Some("cm-1".to_string());
    d.set_sessions(vec![survivor]);

    let (specs, survived) = d.app.take_upgrade_restores(&host);
    assert_eq!(
        specs,
        vec![spec("s2")],
        "the live session must not be forked"
    );
    assert_eq!(survived, 1);
    // Claimed once: a second pass has nothing left to launch.
    assert_eq!(d.app.take_upgrade_restores(&host), (Vec::new(), 0));
}

// =============================================================================
// Rows another client holds
// =============================================================================

/// held by somebody else's terminal. `Enter` behaves differently on each (the
/// second needs a steal), so they must not wear the same glyph. The host's
/// attached-bit overlay is what separates them — and an *unknown* bit (an
/// unreadable pool) must read as free, never as held.
#[test]
fn a_row_held_by_another_client_reads_apart_from_a_free_one() {
    use super::format::Detached;
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut free = session(1, "/srv/free", SessionStatus::Idle);
    free.host = HostId("box".into());
    free.pool_session = Some("cm-free".into());
    free.attached = Some(false);
    let mut held = session(2, "/srv/held", SessionStatus::Idle);
    held.host = HostId("box".into());
    held.pool_session = Some("cm-held".into());
    held.attached = Some(true);
    let mut unknown = session(3, "/srv/unknown", SessionStatus::Idle);
    unknown.host = HostId("box".into());
    unknown.pool_session = Some("cm-unknown".into());
    unknown.attached = None; // the pool couldn't be read
    let here = session(4, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![free, held, unknown, here]);

    let kind = |d: &TestDashboard, pid: u32| {
        let s = d
            .app
            .sessions
            .iter()
            .find(|s| s.launcher_pid == pid)
            .expect("row exists")
            .clone();
        d.app.detached_kind(&s)
    };
    assert_eq!(kind(&d, 1), Some(Detached::Free));
    assert_eq!(kind(&d, 2), Some(Detached::HeldElsewhere));
    assert_eq!(kind(&d, 3), Some(Detached::Free), "unknown is not held");
    assert_eq!(kind(&d, 4), None, "a row with a window here isn't detached");

    // Both glyphs actually reach the override indicator, and they differ.
    let out = d.render();
    assert!(out.contains('\u{1F648}'), "the free row keeps 🙈");
    assert!(out.contains('\u{1F440}'), "the held row draws 👀");

    // The preview panel says which one you're looking at, and names the steal by
    // its live binding rather than a hardcoded key.
    d.app.table_state.select(Some(
        d.app
            .visible_sessions()
            .iter()
            .position(|s| s.launcher_pid == 2)
            .expect("held row is visible"),
    ));
    let placeholder = d.app.preview_placeholder();
    assert!(
        placeholder.contains("another terminal") && placeholder.contains("Space s"),
        "unexpected placeholder: {placeholder}"
    );
}

// =============================================================================
// Attention ranking against a detached row
// =============================================================================

/// …and no status lifts it back out — not even a live blocking prompt. A
/// parked approval or decision is urgent, but it's urgent *elsewhere*: it
/// can't be answered until the row is attached, so seating it above the
/// sessions on this screen buries the work that can be done now.
#[test]
fn an_attention_state_does_not_lift_a_detached_row() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut waiting = session(1, "/srv/away", SessionStatus::WaitingForDecision);
    waiting.host = HostId("box".into());
    waiting.pool_session = Some("cm-away".into());
    let here = session(2, "/home/test/here", SessionStatus::Idle);
    let working = session(3, "/home/test/work", SessionStatus::Active);
    d.set_sessions(vec![waiting, here, working]);

    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(
        order,
        vec![2, 3, 1],
        "a detached decision prompt still sorts below every live row"
    );
}

/// …and `s` doesn't take you there either. The jump key means "take me to the
/// work waiting on me", which a detached row can't offer: its prompt is
/// unanswerable until the row is attached, so landing the cursor there costs a
/// keypress and gives nothing back. When the detached row is the *only* thing
/// wanting attention the key says so, rather than claiming nothing does while
/// an attention icon sits on screen.
#[test]
fn the_attention_jump_skips_a_detached_row() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut away = session(1, "/srv/away", SessionStatus::WaitingForDecision);
    away.host = HostId("box".into());
    away.pool_session = Some("cm-away".into()); // pooled, but unbound
    let here = session(2, "/home/test/here", SessionStatus::WaitingForDecision);
    let working = session(3, "/home/test/work", SessionStatus::Active);
    d.set_sessions(vec![away, here, working]);
    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(order, vec![2, 3, 1]);

    // Sitting on the one live attention row, `s` has nowhere else to go — the
    // detached decision prompt at index 2 is not a candidate.
    d.app.table_state.select(Some(0));
    d.press(KeyCode::Char('s'));
    assert_eq!(d.selected(), Some(0));
    assert_eq!(
        d.app.status_msg.as_deref(),
        Some("Only one session needs attention")
    );

    // With the live row at rest, only the detached one still wants something.
    // The cursor stays put and the status names why.
    d.app.sessions[1].status = SessionStatus::Idle;
    d.app.mark_dirty(Cursor::HoldIndex);
    d.press(KeyCode::Char('s'));
    assert_eq!(d.selected(), Some(0));
    assert_eq!(
        d.app.status_msg.as_deref(),
        Some("Only detached sessions need attention")
    );
}

/// "No sessions need attention" is a claim about every visible row, and one
/// backend cannot back it: Pi has no per-tool approval prompt at all
/// (`AgentCapabilities::approval_gate`), so a Pi session blocked on the user
/// looks exactly like one that is working. The sweep therefore names the backend
/// instead of reading as exhaustive — the treatment `RefreshPreview` already
/// gives a terminal that cannot read a window.
#[test]
fn the_attention_sweep_says_when_a_backend_could_not_have_told_it() {
    let mut d = TestDashboard::new(120, 12);
    let claude = session(1, "/home/test/one", SessionStatus::Idle);
    d.set_sessions(vec![claude.clone()]);
    d.app.table_state.select(Some(0));
    d.press(KeyCode::Char('s'));
    assert_eq!(
        d.app.status_msg.as_deref(),
        Some("No sessions need attention"),
        "every visible backend can report an approval, so the sweep is exhaustive"
    );

    // Add a Pi row and the same keypress stops promising as much.
    let mut pi = session(2, "/home/test/two", SessionStatus::Active);
    pi.agent = crate::agent::AgentKind::Pi;
    d.set_sessions(vec![claude, pi]);
    d.app.table_state.select(Some(0));
    d.press(KeyCode::Char('s'));
    let msg = d.app.status_msg.clone().expect("a status message");
    assert!(
        msg.starts_with("No sessions need attention — Pi has no approval prompt"),
        "the sweep must name the backend that could not answer: {msg}"
    );
}

/// The one thing that does outrank detachment is an explicit pin: `p` is the
/// user saying "keep this in front of me" about that exact row, which is the
/// whole job of the flag — unlike a status, which the dashboard infers.
#[test]
fn a_pin_lifts_a_detached_row() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = HostId("box".into());
    away.pool_session = Some("cm-away".into()); // pooled, but unbound
    let here = session(2, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![away, here]);
    d.app
        .update_flags((HostId("box".into()), 1), Cursor::HoldIndex, |f| {
            f.pinned = true
        });

    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(order, vec![1, 2], "the pinned detached row leads");
}

/// A *follow-up bell* is the same call for a softer signal. The bell is
/// auto-armed on every Active→Idle, so a detached session that merely finished
/// a turn would otherwise float into the attention block and stay there — the
/// exact opposite of what the detached tier is for.
#[test]
fn a_follow_up_bell_does_not_lift_a_detached_row() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = HostId("box".into());
    away.pool_session = Some("cm-away".into()); // pooled, but unbound
    let here = session(2, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![away, here]);
    d.app
        .update_flags((HostId("box".into()), 1), Cursor::HoldIndex, |f| {
            f.follow_up = true
        });

    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(
        order,
        vec![2, 1],
        "the flagged detached row still sorts last"
    );
}

// =============================================================================
// Attach, detach, and what ends a session
// =============================================================================

/// Detachment is a sort key, so retiring a binding has to invalidate the cached
/// visible order. It used to not: the row picked up the unplugged icon (computed
/// live at draw time) but kept its old slot until some unrelated reload happened
/// to bump the version — and nothing reloads when an attach window closes, which
/// is exactly when this fires.
#[test]
fn pruning_a_binding_resorts_the_list() {
    use crate::state::HostId;
    use crate::terminal::WindowId;
    use std::collections::HashSet;
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    let mut here = session(2, "/home/test/here", SessionStatus::Idle);
    here.updated_at -= 60; // older, so recency alone would sort it second
    d.set_sessions(vec![away, here]);
    // Attached: the row is an ordinary idle row, and the newer one leads.
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );
    let order = |d: &TestDashboard| -> Vec<u32> {
        d.app
            .visible_sessions()
            .iter()
            .map(|s| s.launcher_pid)
            .collect()
    };
    assert_eq!(order(&d), vec![1, 2]);

    // Its window died: the prune must move it, not just re-icon it. (The local
    // row's own `launch_id` binding goes too — `set_sessions` seeds one — but a
    // row with no pool session can't be detached, so it doesn't move.)
    let dropped = d.app.prune_detached_sessions(&HashSet::new());
    assert!(dropped.iter().any(|k| k.token == "cm-away"));
    assert_eq!(order(&d), vec![2, 1]);
}

/// Closing a window ends its session (`[remote] on_window_close`, default
/// `close`) — but only when it was the **user** who closed it. Every other way
/// an attach can end must leave the session running, and the dangerous
/// direction is the one this pins: a laptop waking to a dead link reports one
/// per window, and closing sessions there would turn a flaky network into lost
/// work.
#[test]
fn only_a_user_closed_window_ends_its_session() {
    use super::{ReportOrigin, closed_by_the_user};

    // 129 = 128 + SIGHUP: the terminal tore the pty down under a live attach,
    // which is what closing a window (or its tab) does.
    assert!(closed_by_the_user(Some(129)));
    // ssh's 255 — a dropped link *and* a failure to connect. The session is
    // what survived; ending it is the opposite of what's wanted.
    assert!(!closed_by_the_user(Some(255)));
    // An in-session shpool detach returned cleanly: already "leave it running".
    // A session *stolen* from us lands here too — libshpool's steal sends the
    // sitting client a `Detach` and its attach simply exits (`guard_plain_
    // reattach`), so the window we lose to someone else must not take the
    // session they just took over with it.
    assert!(!closed_by_the_user(Some(0)));
    // A reporter that couldn't tell must never be read as intent.
    assert!(!closed_by_the_user(None));
    // Spent, so their windows close — but they reach the wrapper by routes that
    // aren't a window closing, and the default here ends a session.
    assert!(!closed_by_the_user(Some(130)));
    assert!(!closed_by_the_user(Some(143)));

    // And the origin gate: a quitting terminal SIGHUPs every attach window on
    // its way out, taking the dashboard with it, so those 129s are waiting at
    // the next startup. Acting on them would end every session on the host.
    assert_ne!(ReportOrigin::Backlog, ReportOrigin::Live);
}

/// `D` closes its window exactly the way the user's own close does, so it
/// produces an identical 129 — which under `on_window_close = "close"` would end
/// the very session `D` exists to keep running. Nothing in the report tells them
/// apart. What separates them is **ordering**: `D` retires the binding before
/// closing the window, so the report finds nothing to retire and stops at the
/// `continue` above the policy.
///
/// That ordering was merely tidy when the report only retired a binding; it is
/// load-bearing now, and this is what pins it. The same shape protects `X` and
/// restart, which don't retire first but have already ended the session, so
/// their late 129 finds no row and resolves no key.
#[test]
fn detaching_before_the_close_is_what_keeps_d_from_killing() {
    use super::ReportOrigin;
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    d.set_sessions(vec![away]);
    d.app.on_window_close = crate::config::OnWindowClose::Close;
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );

    // `D`: retire, *then* close the window (`Action::DetachRemote`).
    d.app.retire_window_binding(&host, "cm-away");
    // The close the user never sees, arriving as the same 129 a hand-close makes.
    assert!(
        !d.app.apply_detach_reports(
            vec![DetachReport {
                attach_id: Some("attempt".into()),
                host: "box".into(),
                token: "cm-away".into(),
                status: Some(129),
                held_secs: Some(600),
            }],
            ReportOrigin::Live
        ),
        "a report for an already-retired binding must be a no-op"
    );
    assert!(
        d.app.pending_session_close.is_empty(),
        "`D` must leave the session running — that is the whole point of it"
    );
}

/// The session and the terminal can both reuse their identifiers. Only the
/// wrapper that opened the current view can retire it or end its session.
#[test]
fn reattaching_rejects_stale_reports_and_revokes_a_deferred_close() {
    use super::{CLOSE_ON_WINDOW_CLOSE_DELAY, ReportOrigin};
    use crate::backend::{Backend, RemoteBackend};
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    use std::time::Instant;

    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let token = "same-pool";
    let window = WindowId::from(42);
    let mut row = session(1, "/srv/work", SessionStatus::Idle);
    row.host = host.clone();
    row.pool_session = Some(token.into());
    row.window_id = None;
    d.set_sessions(vec![row.clone()]);
    d.app
        .backends
        .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
            host.clone(),
            vec![row.clone()],
        )));
    d.app.on_window_close = crate::config::OnWindowClose::Close;
    let hup = |id: Option<&str>| DetachReport {
        host: host.0.clone(),
        token: token.into(),
        attach_id: id.map(str::to_owned),
        status: Some(129),
        held_secs: Some(10),
    };
    let old = d.app.begin_reattach(&host, token);
    d.app
        .record_window_binding(host.clone(), token.into(), window.clone(), &old);
    d.app.retire_window_binding(&host, token);

    let replacement = d.app.begin_reattach(&host, token);
    assert_ne!(old, replacement);
    assert!(
        !d.app
            .apply_detach_reports(vec![hup(Some(&old))], ReportOrigin::Live)
    );
    d.app
        .record_window_binding(host.clone(), token.into(), window.clone(), &replacement);
    assert!(
        !d.app
            .apply_detach_reports(vec![hup(None), hup(Some(&old))], ReportOrigin::Live)
    );
    assert_eq!(
        d.app.window_bindings.window_for(&host, token),
        Some(&window)
    );
    assert!(d.app.pending_session_close.is_empty());
    assert!(d.app.reap_window_queue.is_empty());

    // A real close queues its kill, hides the row and schedules a pane reap.
    assert!(
        d.app
            .apply_detach_reports(vec![hup(Some(&replacement))], ReportOrigin::Live)
    );
    assert_eq!(d.app.pending_session_close.len(), 1);
    assert!(d.app.backend_for(&host).unwrap().list_sessions().is_empty());
    assert_eq!(
        d.app.reap_window_queue.as_slice(),
        std::slice::from_ref(&window)
    );

    // The user starts reattaching inside the grace period. Even if the spawn
    // reply has yet to arrive at the original deadline, no kill may go out.
    let current = d.app.begin_reattach(&host, token);
    let after = || Instant::now() + CLOSE_ON_WINDOW_CLOSE_DELAY;
    assert!(d.app.take_due_session_closes(after()).is_empty());
    assert_eq!(d.app.backend_for(&host).unwrap().list_sessions().len(), 1);
    // Its own real close arrives BEFORE the terminal returns the reused window.
    assert!(
        !d.app
            .apply_detach_reports(vec![hup(Some(&current))], ReportOrigin::Live)
    );
    d.app
        .record_window_binding(host.clone(), token.into(), window.clone(), &current);
    assert!(d.app.window_bindings.window_for(&host, token).is_none());
    assert_eq!(d.app.reap_window_queue, [window]);
    assert_eq!(
        d.app.take_due_session_closes(after()),
        [(host.clone(), row.key())]
    );
    assert!(
        !d.app
            .apply_detach_reports(vec![hup(Some(&current))], ReportOrigin::Live)
    );
    assert!(d.app.take_due_session_closes(after()).is_empty());
}

#[test]
fn concurrent_attach_completions_respect_a_newer_reattach_or_detach() {
    use crate::state::HostId;
    use crate::terminal::WindowId;

    for older_finishes_first in [false, true] {
        let mut d = TestDashboard::new(120, 12);
        let host = HostId("box".into());
        let token = "pool";
        let window = WindowId::from(42);
        // An open or resume is still waiting on its terminal when the user
        // explicitly reattaches to the row that the host already published.
        let earlier = d.app.window_bindings.begin_attempt();
        let later = d.app.begin_reattach(&host, token);
        let bind = |d: &mut TestDashboard, id: &str| {
            d.app
                .record_window_binding(host.clone(), token.into(), window.clone(), id)
        };
        if older_finishes_first {
            assert!(!bind(&mut d, &earlier));
            assert!(d.app.reap_window_queue.is_empty());
            assert!(bind(&mut d, &later));
        } else {
            assert!(bind(&mut d, &later));
            assert!(!bind(&mut d, &earlier));
        }
        assert_eq!(
            d.app.window_bindings.attach_id_for(&host, token),
            Some(later.as_ref())
        );
        assert!(
            d.app.reap_window_queue.is_empty(),
            "the terminal reused the pane ID"
        );
        let pending_resume = d.app.window_bindings.begin_attempt();
        let newer_resume = d.app.window_bindings.begin_attempt();
        assert!(bind(&mut d, &newer_resume));
        assert!(!bind(&mut d, &pending_resume));
        assert_eq!(
            d.app.window_bindings.attach_id_for(&host, token),
            Some(newer_resume.as_ref())
        );

        let before_detach = d.app.window_bindings.begin_attempt();
        d.app.retire_window_binding(&host, token);
        assert!(!bind(&mut d, &before_detach));
        assert!(d.app.window_bindings.window_for(&host, token).is_none());
        assert!(d.app.pending_session_close.is_empty());
    }
}

#[test]
fn a_late_kill_reply_preserves_the_reopened_session_and_its_reused_pane() {
    use crate::backend::KillOutcome;
    use crate::state::HostId;
    use crate::terminal::WindowId;
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let window = WindowId::from(42);
    d.app
        .record_window_binding(host.clone(), "same".into(), window.clone(), "replacement");
    super::run::apply_kill_result(
        &mut d.app,
        super::KillResult {
            host: host.clone(),
            key: crate::state::SessionKey::from_launcher_pid(42),
            outcome: KillOutcome::Signalled,
            origin: super::KillOrigin::Asked,
            window: Some(super::KillWindow {
                id: window,
                pid: None,
                binding_token: Some("same".into()),
                attach_id: Some("previous".into()),
            }),
        },
    );
    assert_eq!(
        d.app.window_bindings.attach_id_for(&host, "same"),
        Some("replacement")
    );
}

#[tokio::test]
async fn a_new_legacy_window_can_close_before_its_first_host_row() {
    use super::launch::{Request, WindowLaunch};
    use crate::backend::{Backend, ConnState, LaunchPlan, test_support};
    use crate::state::{DetachReport, HostId};
    use crate::terminal::{SpawnResult, SpawnTarget, WindowId};
    use std::time::{Duration, Instant};

    for case in [
        "published",
        "late",
        "rebound",
        "disconnect",
        "replaced-host",
        "expired",
    ] {
        let mut d = TestDashboard::new(120, 12);
        let host = HostId("box".into());
        let token = "cm-claude-100-1";
        let (remote, peer) = test_support::connected(host.clone());
        d.app.backends.push(Backend::Remote(remote.clone()));
        d.app.on_window_close = crate::config::OnWindowClose::Close;
        let id = d.app.window_bindings.begin_attempt();
        d.app.launches.start(
            Request {
                agent: crate::agent::AgentKind::Claude,
                window: WindowLaunch {
                    local_token: id.clone(),
                    host: host.clone(),
                    cwd: "/work".into(),
                    home: "/home/test".into(),
                    target: SpawnTarget::NewTab,
                    title: "session".into(),
                },
                owner: Some(remote.clone()),
            },
            async move {
                Ok(LaunchPlan::AttachRemote {
                    session_name: token.into(),
                    argv: vec!["attach".into()],
                })
            },
        );
        let window = WindowId::from(42);
        tokio::time::timeout(Duration::from_secs(2), async {
            while d.app.launches.working() {
                let spawned = window.clone();
                d.app.launches.poll(
                    |_| true,
                    move |_| {
                        let spawned = spawned.clone();
                        async move {
                            Ok(SpawnResult {
                                window: Some(spawned),
                                tab: None,
                            })
                        }
                    },
                    Instant::now(),
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiting for the synthetic window spawn");
        let _guard = bindings_file_guard();
        d.app
            .record_window_binding(host.clone(), token.into(), window, &id);
        let mut row = session(123, "/work", SessionStatus::Starting);
        row.host = host.clone();
        row.pool_session = Some(token.into());
        if case == "published" {
            peer.snapshot(vec![row.clone()]);
        }
        d.app.apply_detach_reports(
            vec![DetachReport {
                host: host.0.clone(),
                token: token.into(),
                attach_id: Some(id.to_string()),
                status: Some(129),
                held_secs: Some(0),
            }],
            super::ReportOrigin::Live,
        );
        assert!(d.app.take_due_session_closes(Instant::now()).is_empty());
        let after_grace = Instant::now() + super::CLOSE_ON_WINDOW_CLOSE_DELAY;
        if case == "published" {
            assert_eq!(
                d.app.take_due_session_closes(after_grace),
                [(host, row.key())]
            );
            continue;
        }
        assert_eq!(d.app.unconfirmed_window_closes.len(), 1);
        assert!(d.app.take_due_session_closes(after_grace).is_empty());
        let expires = d.app.unconfirmed_window_closes[0].launch.expires;
        match case {
            "rebound" => {
                d.app.begin_reattach(&host, token);
            }
            "disconnect" => {
                remote.simulate_link_for_tests(ConnState::Disconnected, false);
            }
            "replaced-host" => {
                d.app.backends.pop();
                d.app
                    .backends
                    .push(Backend::Remote(test_support::connected(host.clone()).0));
            }
            _ => {}
        }
        peer.snapshot(vec![row.clone()]);
        let due = d.app.take_due_session_closes(if case == "expired" {
            expires
        } else {
            after_grace
        });
        if case == "late" {
            assert_eq!(due, [(host, row.key())]);
        } else {
            assert!(due.is_empty(), "{case} must abandon the earlier close");
        }
        assert!(d.app.unconfirmed_window_closes.is_empty());
        assert!(d.app.take_due_session_closes(expires).is_empty());
    }
}

/// …and the snapshot prune getting there first must **not** be mistaken for that
/// ordering. Two detectors watch an attach window die and only one of them knows
/// *how* it died: the snapshot says "gone", the report carries the 129 that
/// `[remote] on_window_close` turns on. When the prune wins, the report used to
/// find nothing to retire and stop at the same `continue` `D` relies on — so a
/// closed window left its session running.
///
/// This is the shape the bug actually took, which is why it looked like it
/// depended on how many windows were open: closing the **last** attach window
/// hands focus back to the dashboard, `FocusGained` arms the prune on the spot,
/// and the snapshot beats the wrapper's report. Close one of several and focus
/// lands on a sibling, nothing arms, and the report wins.
#[test]
fn a_prune_that_beats_the_report_still_closes_the_session() {
    use super::ReportOrigin;
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    use std::collections::HashSet;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    d.set_sessions(vec![away]);
    d.app.on_window_close = crate::config::OnWindowClose::Close;
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );

    // The focus-armed snapshot prune runs first and sees no live windows.
    d.app.prune_detached_sessions(&HashSet::new());
    // The wrapper's report lands a moment later, naming the status the snapshot
    // could never have known.
    assert!(d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(129),
            held_secs: Some(600),
        }],
        ReportOrigin::Live
    ));
    assert_eq!(
        d.app.pending_session_close.len(),
        1,
        "a user-closed window must end its session whichever detector saw it first"
    );

    // A dropped link retires the same way and must still keep its session: the
    // recovered binding changes who answers the report, never what it says.
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(901u64),
        "attempt",
    );
    d.app.pending_session_close.clear();
    d.app.prune_detached_sessions(&HashSet::new());
    d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(255),
            held_secs: Some(600),
        }],
        ReportOrigin::Live,
    );
    assert!(
        d.app.pending_session_close.is_empty(),
        "ssh's 255 is a dropped link, not a close — grace map or not"
    );
}

/// The whole-batch version of the above, through `apply_detach_reports`: a
/// user-closed window queues its session for closing, a dropped link does not,
/// and a backlogged report never does whatever its status says.
#[test]
fn a_reported_window_close_queues_only_its_own_session() {
    use super::ReportOrigin;
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let pooled = |pid: u32, token: &str| {
        let mut s = session(pid, "/srv/work", SessionStatus::Idle);
        s.host = host.clone();
        s.pool_session = Some(token.to_string());
        s.window_id = None;
        s
    };
    d.set_sessions(vec![
        pooled(1, "cm-one"),
        pooled(2, "cm-two"),
        pooled(3, "cm-three"),
    ]);
    for (token, wid) in [("cm-one", 901u64), ("cm-two", 902), ("cm-three", 903)] {
        d.app
            .record_window_binding(host.clone(), token.into(), WindowId::from(wid), "attempt");
    }

    // Pinned rather than inherited: the default is `Close`, but a developer
    // whose own config says otherwise must not see this test fail.
    d.app.on_window_close = crate::config::OnWindowClose::Close;

    let report = |token: &str, status: i32| DetachReport {
        attach_id: Some("attempt".into()),
        host: "box".into(),
        token: token.into(),
        status: Some(status),
        held_secs: Some(600),
    };
    // A live 129 — the user closed this one.
    assert!(
        d.app
            .apply_detach_reports(vec![report("cm-one", 129)], ReportOrigin::Live)
    );
    // A live 255 — the link died under it.
    assert!(
        d.app
            .apply_detach_reports(vec![report("cm-two", 255)], ReportOrigin::Live)
    );
    // A backlogged 129 — indistinguishable from a terminal quit, so no.
    assert!(
        d.app
            .apply_detach_reports(vec![report("cm-three", 129)], ReportOrigin::Backlog)
    );

    let queued: Vec<String> = d
        .app
        .pending_session_close
        .iter()
        .map(|p| p.key.to_string())
        .collect();
    assert_eq!(
        queued,
        vec![crate::state::SessionKey::from_launcher_pid(1).to_string()],
        "only the user-closed window's session is queued"
    );
    // All three bindings are retired either way — the policy decides the
    // session's fate, never whether the window is still bound.
    assert!(d.app.window_bindings.window_for(&host, "cm-two").is_none());
    assert!(
        d.app
            .window_bindings
            .window_for(&host, "cm-three")
            .is_none()
    );

    // `detach` opts out entirely: the same user-closed window queues nothing.
    d.app.pending_session_close.clear();
    d.app.on_window_close = crate::config::OnWindowClose::Detach;
    d.app.record_window_binding(
        host.clone(),
        "cm-two".into(),
        WindowId::from(902u64),
        "attempt",
    );
    assert!(
        d.app
            .apply_detach_reports(vec![report("cm-two", 129)], ReportOrigin::Live)
    );
    assert!(d.app.pending_session_close.is_empty());
}

/// The two refusals captain-miao mints itself say what happened, in the
/// dashboard, rather than pointing at a window the user is not looking at.
///
/// They earn that because an attach is the only operation that actually takes
/// the pty's lock: its refusal is a transaction's answer, authoritative for the
/// instant it happened, where any query about the same session is a sample. A
/// refusal we did *not* mint keeps the old text — its reason exists only as
/// output held in that window.
#[test]
fn a_refused_attach_names_its_reason() {
    use super::ReportOrigin;
    use crate::state::{ATTACH_EXIT_BUSY, ATTACH_EXIT_STALE, DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let pooled = |pid: u32, token: &str| {
        let mut s = session(pid, "/srv/work", SessionStatus::Idle);
        s.host = host.clone();
        s.pool_session = Some(token.to_string());
        s.window_id = None;
        s
    };
    d.set_sessions(vec![pooled(1, "cm-one"), pooled(2, "cm-two")]);

    // A refusal arrives the instant the wrapper exits, so the window it was
    // holding is not "spent" — that is the branch these statuses land in.
    let refused = |token: &str, status: i32| DetachReport {
        attach_id: Some("attempt".into()),
        host: "box".into(),
        token: token.into(),
        status: Some(status),
        held_secs: Some(0),
    };
    let apply = |d: &mut TestDashboard, report: DetachReport, wid: u64| {
        let token = report.token.clone();
        d.app
            .record_window_binding(host.clone(), token, WindowId::from(wid), "attempt");
        d.app.apply_detach_reports(vec![report], ReportOrigin::Live);
        d.app.status_msg.clone().expect("a status was set")
    };

    let msg = apply(&mut d, refused("cm-one", ATTACH_EXIT_BUSY), 901);
    assert!(
        msg.contains("cm-one") && msg.contains("attached in another terminal"),
        "busy should name the session and the reason, got {msg:?}"
    );
    assert!(
        msg.contains(
            &d.app
                .keymap
                .primary_key(super::keymap::Command::StealAttach)
                .expect("a steal binding")
        ),
        "and offer the steal by its live binding, got {msg:?}"
    );

    let msg = apply(&mut d, refused("cm-two", ATTACH_EXIT_STALE), 902);
    assert!(
        msg.contains("cm-two") && msg.contains("no longer a live session"),
        "stale should say the session is gone, got {msg:?}"
    );

    // Anything else — ssh auth, a missing server — reads the same as before.
    let msg = apply(&mut d, refused("cm-one", 255), 903);
    assert!(
        msg.contains("see its window"),
        "an unminted status keeps pointing at the window, got {msg:?}"
    );
}

// =============================================================================
// Queued window closes
// =============================================================================

/// A queued close waits before it goes out, and that wait is the guard against
/// the one event that looks exactly like a user closing every window at once: a
/// terminal quitting. The dashboard dies with it in milliseconds, so anything
/// still waiting is never sent — which only works if the queue really is
/// time-gated rather than drained on sight.
#[test]
fn a_queued_close_waits_out_its_delay_before_going_anywhere() {
    use super::{CLOSE_ON_WINDOW_CLOSE_DELAY, ReportOrigin};
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    use std::time::Instant;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    d.set_sessions(vec![away]);
    d.app.on_window_close = crate::config::OnWindowClose::Close;
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );

    let queued_at = Instant::now();
    assert!(d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(129),
            held_secs: Some(600),
        }],
        ReportOrigin::Live
    ));
    let queued_after = Instant::now();

    // Nothing goes out on the tick that queued it — a dashboard dying right here
    // (its terminal quitting) takes the kill with it.
    assert!(
        d.app.take_due_session_closes(queued_at).is_empty(),
        "a close must not fire on the tick that queued it"
    );
    assert!(
        d.app
            .take_due_session_closes(queued_at + CLOSE_ON_WINDOW_CLOSE_DELAY / 2)
            .is_empty(),
        "nor part way through the delay"
    );
    // Still queued, and the loop knows when to come back for it.
    assert!(d.app.next_session_close_due().is_some());

    // Measured from *after* the call, since the queue stamps its own `now`
    // inside it — `queued_at + DELAY` would miss the deadline by that sliver.
    let due = d
        .app
        .take_due_session_closes(queued_after + CLOSE_ON_WINDOW_CLOSE_DELAY);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0, host);
    assert_eq!(due[0].1, crate::state::SessionKey::from_launcher_pid(1));
    // Taken once: the loop drains every tick, and a second pass must not
    // re-signal a session already asked to end.
    assert!(
        d.app
            .take_due_session_closes(queued_after + CLOSE_ON_WINDOW_CLOSE_DELAY * 10)
            .is_empty()
    );
    assert!(d.app.next_session_close_due().is_none());
}

/// …and none of that wait is on screen. The row goes when the close is *queued*,
/// a second before the kill it is waiting for.
///
/// Left visible, that second was the whole of what closing a remote window
/// looked like: the binding is retired, so the row drops to the detached tier
/// still carrying the pool's `attached = true` — the bit *our own* attach set —
/// and reads as "another terminal has this", offering a steal for a session
/// nobody holds and this dashboard has already decided to end. Hiding it here
/// costs nothing the queue doesn't already cost: a dashboard that dies inside
/// the delay drops the close and the presumption together.
#[test]
fn a_queued_close_takes_its_row_with_it_immediately() {
    use super::ReportOrigin;
    use crate::backend::{Backend, RemoteBackend};
    use crate::state::{DetachReport, HostId, SessionKey};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    // The host mirrors the session as attached — which it is, to the window
    // about to be closed. Nothing will arrive to correct that: this backend has
    // no connection, so what the row does next is the dashboard's own doing.
    away.attached = Some(true);
    d.set_sessions(vec![away.clone()]);
    d.app
        .backends
        .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
            host.clone(),
            vec![away],
        )));
    d.app.on_window_close = crate::config::OnWindowClose::Close;
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );

    let rows = |d: &TestDashboard| {
        d.app
            .backend_for(&host)
            .expect("the host's backend")
            .list_sessions()
            .len()
    };
    assert_eq!(rows(&d), 1);

    assert!(d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(129),
            held_secs: Some(600),
        }],
        ReportOrigin::Live
    ));

    assert_eq!(
        rows(&d),
        0,
        "the row must go with the window, not with the kill a second later"
    );
    // And the kill is still owed: hiding the row is a presumption about a
    // request that has yet to go out, never a substitute for making it.
    assert_eq!(
        d.app
            .pending_session_close
            .iter()
            .map(|p| p.key.clone())
            .collect::<Vec<_>>(),
        vec![SessionKey::from_launcher_pid(1)]
    );
}

// =============================================================================
// Detach reports and the expectation bit
// =============================================================================

/// Where the session *stays* — `D`, or a closed window under
/// `on_window_close = "detach"` — the row has to lose the attached bit with its
/// window, because the bit is one our own attach set and the host won't know
/// otherwise until its pool hook has crossed the link.
///
/// Left alone for that round trip, the row is detached *and* attached, which is
/// the dashboard's spelling of "another terminal has this": 👀 instead of 🙈,
/// and `Enter` offering to steal a session the user has just put down.
#[test]
fn a_detach_lowers_the_bit_its_own_attach_raised() {
    use super::ReportOrigin;
    use super::format::Detached;
    use crate::backend::{Backend, RemoteBackend};
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let pooled = |pid: u32, token: &str| {
        let mut s = session(pid, "/srv/work", SessionStatus::Idle);
        s.host = host.clone();
        s.pool_session = Some(token.to_string());
        s.window_id = None;
        // Attached — to the window this dashboard is about to give up.
        s.attached = Some(true);
        s
    };
    let (detached_by_key, closed_by_hand) = (pooled(1, "cm-one"), pooled(2, "cm-two"));
    d.set_sessions(vec![detached_by_key.clone(), closed_by_hand.clone()]);
    d.app
        .backends
        .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
            host.clone(),
            vec![detached_by_key, closed_by_hand],
        )));
    for (token, wid) in [("cm-one", 901u64), ("cm-two", 902)] {
        d.app
            .record_window_binding(host.clone(), token.into(), WindowId::from(wid), "attempt");
    }

    // `D` on the first row.
    d.app.retire_window_binding(&host, "cm-one");
    // A hand-closed window on the second, with the policy that keeps the
    // session: no kill, so the row stays and its bit is all it has.
    d.app.on_window_close = crate::config::OnWindowClose::Detach;
    assert!(d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-two".into(),
            status: Some(129),
            held_secs: Some(600),
        }],
        ReportOrigin::Live
    ));

    // What the next reload will carry — both rows still there, neither attached.
    let mut rows = d
        .app
        .backend_for(&host)
        .expect("the host's backend")
        .list_sessions();
    rows.sort_by_key(|s| s.launcher_pid);
    assert_eq!(rows.len(), 2, "a detach ends no session");
    assert_eq!(
        rows.iter().map(|s| s.attached).collect::<Vec<_>>(),
        vec![Some(false), Some(false)]
    );
    // …and that is what turns 👀 back into 🙈: free to take, no steal implied.
    d.set_sessions(rows);
    for s in d.app.sessions.clone() {
        assert_eq!(d.app.detached_kind(&s), Some(Detached::Free));
    }
}

/// A detach report is the *event* that replaces polling the window tree: the
/// attach window tells us its session ended, and the row must go detached (and
/// re-sort) without waiting for a snapshot. Crucially it behaves like
/// `prune_dead`, not like `D` — the expected-attached memory survives, because a
/// closed window and a dropped ssh are indistinguishable from here and both
/// should come back when the host reconnects.
#[test]
fn a_detach_report_retires_the_binding_but_not_the_expectation() {
    use super::ReportOrigin;
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    let here = session(2, "/home/test/here", SessionStatus::Idle);
    d.set_sessions(vec![away, here]);
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );
    assert!(!d.app.is_detached_row(&d.app.sessions[0].clone()));

    let changed = d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(0),
            held_secs: Some(600),
        }],
        ReportOrigin::Live,
    );
    assert!(changed);
    assert!(d.app.is_detached_row(&d.app.sessions[0].clone()));
    // The row sank on the strength of the report alone — no snapshot involved.
    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(order, vec![2, 1]);
    // …and auto-reattach still knows to bring it back on a reconnect.
    assert_eq!(
        d.app.window_bindings.expected_without_window(&host),
        vec!["cm-away".to_string()]
    );
    // The window it was bound to is queued for closing — the backstop for the
    // window the wrapper didn't close itself, which the next `Enter` would
    // otherwise spawn a sibling for.
    assert_eq!(d.app.reap_window_queue, vec![WindowId::from(900u64)]);

    // A report for a binding we no longer hold is a no-op, not a wobble: the
    // snapshot prune or a `D` may well have got there first.
    assert!(!d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(0),
            held_secs: Some(600),
        }],
        ReportOrigin::Live
    ));
}

/// Attaching and detaching flip `is_detached_row`, which is a *sort key* — so a
/// binding change slides the selected row to the other end of the list while the
/// cursor, being a bare index, stays put and silently re-points at whichever
/// session took its slot. The cursor must follow the session instead.
#[test]
fn the_cursor_follows_a_session_across_an_attach_detach_resort() {
    use super::ReportOrigin;
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    let mut here = session(2, "/home/test/here", SessionStatus::Idle);
    here.updated_at -= 60; // older, so the attached pooled row sorts first
    d.set_sessions(vec![away, here]);
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );

    let index_of = |d: &TestDashboard, pid: u32| {
        d.app
            .visible_sessions()
            .iter()
            .position(|s| s.launcher_pid == pid)
            .expect("row is visible")
    };
    // Park the cursor on the attached pooled row.
    let attached_at = index_of(&d, 1);
    d.app.table_state.select(Some(attached_at));

    // Its attach window reports its end: the row sinks into the detached tier
    // and the other row rises into the index it vacated.
    assert!(d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            status: Some(0),
            held_secs: Some(600),
        }],
        ReportOrigin::Live
    ));
    let detached_at = index_of(&d, 1);
    assert_ne!(
        detached_at, attached_at,
        "the detach must actually re-sort the row, or this test proves nothing"
    );
    assert_eq!(
        d.app.selected_pid(),
        Some(1),
        "the cursor follows the session that detached, not the index it left"
    );
    assert_eq!(d.app.table_state.selected(), Some(detached_at));

    // Re-attaching floats it back out of the tier; the cursor rides along again.
    d.app
        .record_window_binding(host, "cm-away".into(), WindowId::from(901u64), "attempt");
    assert_eq!(d.app.selected_pid(), Some(1));
    assert_eq!(d.app.table_state.selected(), Some(index_of(&d, 1)));

    // And an explicit `D` (the same retire, minus the report) keeps it too.
    d.app
        .retire_window_binding(&HostId("box".into()), "cm-away");
    assert_eq!(
        d.app.selected_pid(),
        Some(1),
        "`D` sinks the row it acts on — the cursor stays on that session"
    );
}

/// A window left behind by a dropped ssh shows a dead session's last frame while
/// the row says detached — and `Enter` then opens a *second* window beside it.
/// So a spent attach's window is closed. But a *refused* attach's window is the
/// only place its error exists, so that one stays: the two are told apart by
/// exit status plus how long it ran.
#[test]
fn a_spent_attach_window_is_closed_but_a_refused_one_is_kept() {
    use super::attach_window_is_spent;
    use std::time::Duration;
    let grace = super::ATTACH_STARTUP_GRACE;

    // Ran and ended: a clean detach, and a link that died mid-session (ssh's
    // 255, indistinguishable by status alone from a failure to connect — which
    // is exactly why the duration is consulted).
    assert!(attach_window_is_spent(Duration::from_secs(1), Some(0)));
    assert!(attach_window_is_spent(grace, Some(255)));
    // The window was torn down under the wrapper (128 + SIGHUP). Never a
    // refusal, whatever the duration — otherwise closing a window seconds after
    // opening it would be announced as a failed attach, pointing at a window
    // that is already gone.
    assert!(attach_window_is_spent(Duration::from_secs(1), Some(129)));
    // A reporter that couldn't determine a status reads as clean.
    assert!(attach_window_is_spent(Duration::from_secs(1), None));

    // Refused on arrival — busy, stale name, ssh auth. The window holds the only
    // copy of that message.
    assert!(!attach_window_is_spent(Duration::from_millis(200), Some(1)));
    assert!(!attach_window_is_spent(Duration::from_secs(2), Some(255)));
}

/// The duration that decides the above comes from the *wrapper*, which measured
/// it in wall clock, not from the binding, whose age is an `Instant` — and
/// CLOCK_MONOTONIC does not advance while the machine is suspended. A laptop
/// that slept through an attach and woke to a dead ssh is the case: hours of
/// attach, seconds of monotonic age, and reading the binding would file the
/// overnight drop as a refused attach and strand its window on screen.
#[test]
fn a_report_is_judged_by_the_wrappers_clock_not_the_bindings() {
    use super::ReportOrigin;
    use crate::state::{DetachReport, HostId};
    use crate::terminal::WindowId;
    let _guard = bindings_file_guard();
    let mut d = TestDashboard::new(120, 12);
    let host = HostId("box".into());
    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = host.clone();
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    d.set_sessions(vec![away]);
    // Bound just now, so the binding's own age is milliseconds — the shape a
    // suspend leaves behind, and inside `ATTACH_STARTUP_GRACE`.
    d.app.record_window_binding(
        host.clone(),
        "cm-away".into(),
        WindowId::from(900u64),
        "attempt",
    );

    assert!(d.app.apply_detach_reports(
        vec![DetachReport {
            attach_id: Some("attempt".into()),
            host: "box".into(),
            token: "cm-away".into(),
            // ssh's mid-session drop — the status that can't decide alone.
            status: Some(255),
            held_secs: Some(8 * 60 * 60),
        }],
        ReportOrigin::Live
    ));
    assert_eq!(
        d.app.reap_window_queue,
        vec![WindowId::from(900u64)],
        "an eight-hour attach that dropped is spent, whatever the binding's \
         monotonic age says"
    );
    assert!(
        !d.app.status_is_error,
        "and it is not announced as a failed attach"
    );
}

/// The preview panel is a capture of the row's *local* window, so a detached row
/// has nothing to show — ever, not "yet". It used to claim "(no session
/// selected)" in the one case it fires most often.
#[test]
fn preview_placeholder_names_the_detached_case() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    assert_eq!(d.app.preview_placeholder(), "(no session selected)");

    let mut away = session(1, "/srv/away", SessionStatus::Idle);
    away.host = HostId("box".into());
    away.pool_session = Some("cm-away".into());
    away.window_id = None;
    d.set_sessions(vec![away]);
    assert_eq!(
        d.app.preview_placeholder(),
        "(detached — attach with Enter to preview)"
    );

    // A local row with a live binding is genuinely mid-fetch.
    d.set_sessions(vec![session(2, "/home/test/here", SessionStatus::Idle)]);
    assert_eq!(d.app.preview_placeholder(), "(loading…)");
}

/// The attach overlay is the only feedback an `Enter` on a detached row gets:
/// the attach runs inline in the run loop, so nothing repaints until the window
/// is up. It draws over whatever else is on screen, independent of `input_mode`
/// (the `Space s` steal reaches it straight out of a confirm).
#[test]
fn the_attaching_overlay_draws_over_everything() {
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    assert!(!d.render().contains("Attaching"));

    d.app.attaching = Some("cm-away".to_string());
    let out = d.render();
    assert!(out.contains("Attaching to cm-away…"), "{out}");
}

// =============================================================================
// Unknown hosts, the reconnect sweep, served flags
// =============================================================================

/// `backend_for` must never silently fall back to localhost (§9's one
/// correctness-grade leak): a row carrying a host that's no longer configured
/// would otherwise aim its kill or its open at the wrong machine.
#[test]
fn backend_for_reports_an_unknown_host_instead_of_guessing() {
    use crate::state::HostId;
    let d = TestDashboard::new(120, 10);
    assert!(d.app.backend_for(&HostId::local()).is_some());
    assert!(d.app.backend_for(&HostId("ghost".into())).is_none());
}

/// The reconnect sweep fires on a `Disconnected → Connected` edge only, and only
/// for sessions the dashboard *expects* to be attached to (§7). A first sighting
/// is the initial connect, not a reconnect, so it must not queue anything.
#[test]
fn reconnect_sweep_only_reattaches_expected_sessions() {
    use crate::state::HostId;
    let host = HostId("box".into());
    let mut d = TestDashboard::new(120, 10);

    let mut s = session(1, "/srv/p", SessionStatus::Idle);
    s.host = host.clone();
    s.pool_session = Some("cm-1".into());
    let mut other = session(2, "/srv/q", SessionStatus::Idle);
    other.host = host.clone();
    other.pool_session = Some("cm-2".into());
    d.app.sessions = vec![s, other];

    // `cm-1` was attached and its window died with the link; `cm-2` was never
    // attached at all.
    d.app
        .window_bindings
        .record(host.clone(), "cm-1".into(), WindowId::from(9u64), None);
    d.app.window_bindings.prune_dead(&Default::default());

    // First sighting of the host is the *initial* connect, not a reconnect:
    // startup recovery is the binding re-seed's job, so nothing is queued.
    assert!(d.app.reattach_targets(&host, None, 0).is_empty());
    // An unchanged epoch means the host never dropped.
    assert!(d.app.reattach_targets(&host, Some(3), 3).is_empty());

    // A real reconnect brings back exactly what was open — `cm-1`, not `cm-2`,
    // which the user never attached to.
    assert_eq!(
        d.app.reattach_targets(&host, Some(0), 1),
        vec!["cm-1".to_string()]
    );

    // A deliberate `D` retires the expectation for good, so a later reconnect
    // leaves that session detached — the whole point of tracking intent.
    d.app.window_bindings.remove(&host, "cm-1");
    assert!(d.app.reattach_targets(&host, Some(1), 2).is_empty());
}

/// A host's flags are its own: when the host serves them, the dashboard adopts
/// what it reports rather than keeping a divergent local copy (§9).
#[test]
fn host_served_flags_are_adopted_onto_rows() {
    use crate::state::{HostId, SessionFlags as HostFlags};
    for host in [HostId::local(), HostId("box".into())] {
        let mut d = TestDashboard::new(120, 10);
        let mut s = session(1, "/srv/p", SessionStatus::Idle);
        s.host = host;
        s.flags = Some(HostFlags {
            pinned: true,
            follow_up: true,
        });
        d.app.sessions = vec![s];
        d.app.adopt_host_flags();

        let key = super::flag_key(&d.app.sessions[0]);
        assert!(d.app.flags_of(&key).pinned);
        assert!(d.app.flags_of(&key).follow_up);
        // A locally-issued pin sequence sorts among this dashboard's pins.
        assert!(d.app.flags_of(&key).pin_seq > 0);
    }
}

#[test]
fn loading_preferences_preserves_local_host_flags_and_restores_pin_order() {
    use crate::state::SessionFlags as HostFlags;
    let temp = tempfile::tempdir().unwrap();
    let mut d = TestDashboard::new(120, 10);
    let path = temp.path().join("dashboard-overrides.json");
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(path.clone(), "0.11.0");
    let mut first = session(1, "/workspace/first", SessionStatus::Idle);
    let mut second = session(2, "/workspace/second", SessionStatus::Idle);
    first.flags = Some(HostFlags {
        pinned: true,
        follow_up: true,
    });
    second.flags = Some(HostFlags {
        pinned: true,
        follow_up: false,
    });
    d.app.sessions = vec![first, second];
    d.app.adopt_host_flags();
    crate::state::write_json_atomic(&path, &serde_json::json!({"pin_order": [2, 1]})).unwrap();
    d.app.load_overrides();
    let first = d.app.flags_of(&super::flag_key(&d.app.sessions[0]));
    let second = d.app.flags_of(&super::flag_key(&d.app.sessions[1]));
    assert!(first.pinned && first.follow_up);
    assert!(second.pinned && !second.follow_up);
    assert!(first.pin_seq > second.pin_seq);
    d.app.save_overrides();
    let saved: serde_json::Value = crate::state::read_json(&path).unwrap();
    assert_eq!(saved["pin_order"], serde_json::json!([2, 1]));
    assert!(saved.get("pinned").is_none());
    assert!(saved.get("follow_up").is_none());
}

/// The other direction, and the one the bell hangs on: a host that serves
/// *cleared* flags clears this dashboard's copy too.
///
/// `None` means unavailable, so the host must say "all false" to clear. Without
/// it, adoption could only ever add flags: a follow-up the host was told to drop
/// would come back on the very next reload, which is what once made a pooled
/// row's auto-armed bell impossible to put out.
#[test]
fn a_host_served_clear_puts_out_a_locally_armed_bell() {
    use crate::state::{HostId, SessionFlags as HostFlags};
    let mut d = TestDashboard::new(120, 10);
    let mut s = session(1, "/srv/p", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-1".into());
    s.flags = Some(HostFlags::default());
    let key = super::flag_key(&s);
    d.app.sessions = vec![s];
    // Armed here by the Active→Idle auto-mark, and cleared on the host since.
    d.app
        .update_flags(key.clone(), Cursor::HoldIndex, |f| f.follow_up = true);
    assert!(d.app.is_attention_row(&d.app.sessions[0]));

    d.app.adopt_host_flags();
    assert!(!d.app.flags_of(&key).follow_up);
    assert!(!d.app.is_attention_row(&d.app.sessions[0]));
}

// =============================================================================
// Attention counts and rank
// =============================================================================

/// The tab label is what the dashboard says about itself while you are looking
/// at some *other* tab, so the number behind it has to be the whole picture —
/// and has to disappear when there is nothing to say.
#[test]
fn the_tab_label_carries_the_unfiltered_attention_count() {
    use super::dashboard_tab_title;
    let mut d = TestDashboard::new(120, 10);
    let waiting = session(1, "/home/test/a", SessionStatus::WaitingForApproval);
    let deciding = session(2, "/home/test/b", SessionStatus::WaitingForDecision);
    d.set_sessions(vec![
        waiting.clone(),
        deciding.clone(),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);
    assert_eq!(d.app.attention_count(), 2);
    assert_eq!(dashboard_tab_title(d.app.attention_count()), "miao (2)");

    // A search narrows what you're looking at, never what wants you — and the
    // label is read from a tab where the filter isn't even visible.
    d.app.search_filter = Some("zzz".into());
    d.app.mark_dirty(Cursor::Top); // what the search handler does; the order is cached
    assert_eq!(d.app.visible_sessions().len(), 0);
    assert_eq!(d.app.attention_count(), 2);

    // Answering one of them takes it off the count.
    let mut answered = waiting.clone();
    answered.status = SessionStatus::Idle;
    d.set_sessions(vec![
        answered,
        deciding.clone(),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);
    assert_eq!(d.app.attention_count(), 1);
    assert_eq!(dashboard_tab_title(d.app.attention_count()), "miao (1)");

    // Nothing waiting reads as a bare name: a parenthesised zero that is always
    // on screen is exactly the thing the count exists to *not* be.
    let mut decided = deciding.clone();
    decided.status = SessionStatus::Idle;
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        decided,
        session(3, "/home/test/c", SessionStatus::Active),
    ]);
    assert_eq!(d.app.attention_count(), 0);
    assert_eq!(dashboard_tab_title(0), "miao");
}

#[test]
fn attention_sessions_sort_first() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(3, "/home/test/a", SessionStatus::WaitingForApproval),
    ]);

    // Attention sessions sort first, so pid 3 (WaitingForApproval) is row 0
    // and pid 1 (Active) is row 1.
    assert_eq!(d.selected(), Some(0));
    let action = d.press(KeyCode::Enter);
    assert!(matches!(action, Some(Action::FocusWindow(w)) if w == WindowId::from(300)));

    d.press(KeyCode::Char('j'));
    let action = d.press(KeyCode::Enter);
    assert!(matches!(action, Some(Action::FocusWindow(w)) if w == WindowId::from(100)));
}

#[test]
fn failed_to_start_floats_to_attention_rank() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::FailedToStart),
    ]);
    // A failed launch is needs-attention, so it sorts above both the working
    // and idle rows — row 0 is the failed pid 3 (window 300).
    assert_eq!(d.selected(), Some(0));
    let action = d.press(KeyCode::Enter);
    assert!(matches!(action, Some(Action::FocusWindow(w)) if w == WindowId::from(300)));
}

#[test]
fn equal_timestamps_tie_break_on_host_then_pid() {
    let mut d = TestDashboard::new(120, 15);
    let row = |pid, host: &str| {
        let mut s = session(pid, "/home/test/a", SessionStatus::Idle);
        if host != "local" {
            s.host = crate::state::HostId(host.into());
        }
        s
    };
    let expected = vec![
        ("local".to_string(), 2),
        ("local".to_string(), 5),
        ("alpha".to_string(), 1),
        ("alpha".to_string(), 9),
        ("beta".to_string(), 3),
    ];
    // Two arrival orders must rank identically.
    for arrival in [
        vec![
            row(9, "alpha"),
            row(5, "local"),
            row(3, "beta"),
            row(2, "local"),
            row(1, "alpha"),
        ],
        vec![
            row(1, "alpha"),
            row(3, "beta"),
            row(2, "local"),
            row(9, "alpha"),
            row(5, "local"),
        ],
    ] {
        d.set_sessions(arrival);
        let order: Vec<_> = d
            .app
            .visible_sessions()
            .iter()
            .map(|s| (s.host.0.clone(), s.launcher_pid))
            .collect();
        assert_eq!(order, expected);
    }
}

#[test]
fn follow_up_ranks_above_idle_and_idle_sorts_by_recency() {
    let mut d = TestDashboard::new(120, 15);
    // updated_at descending by pid so a pure recency sort would order the rows
    // 4,3,2,1 — the assertion below proves the rank tiers dominate recency.
    let mut approval = session(1, "/home/test/a", SessionStatus::WaitingForApproval);
    approval.updated_at = 700;
    let mut follow = session(2, "/home/test/b", SessionStatus::Idle);
    follow.updated_at = 800;
    let mut review = session(3, "/home/test/c", SessionStatus::Idle);
    review.updated_at = 900;
    let mut idle = session(4, "/home/test/d", SessionStatus::Idle);
    idle.updated_at = 1000;
    d.set_sessions(vec![approval, follow, review, idle]);

    // Mark pid 2 needs-input (follow_up) so it occupies the follow-up tier.
    d.app.update_flags(
        super::flag_key(&d.app.sessions[1]),
        Cursor::HoldIndex,
        |f| {
            f.follow_up = true;
        },
    );

    // Approval and follow-up precede both Idle rows, which sort by recency.
    let order: Vec<u32> = d
        .app
        .visible_sessions()
        .iter()
        .map(|s| s.launcher_pid)
        .collect();
    assert_eq!(order, vec![1, 2, 4, 3]);
}

#[test]
fn clearing_follow_up_on_focus_keeps_cursor_on_the_session() {
    let mut d = TestDashboard::new(120, 15);
    // pid 1 is older; once it drops out of the follow-up tier it sorts *below*
    // the more-recent pid 2 (plain idle sorts newest-first).
    let mut older = session(1, "/home/test/a", SessionStatus::Idle);
    older.updated_at = 100;
    let mut newer = session(2, "/home/test/b", SessionStatus::Idle);
    newer.updated_at = 200;
    d.set_sessions(vec![older, newer]);

    // Mark pid 1 needs-input so it floats to the follow-up tier at the top.
    let key = super::flag_key(&d.app.sessions[0]);
    d.app
        .update_flags(key.clone(), Cursor::HoldIndex, |f| f.follow_up = true);
    assert_eq!(
        d.app
            .visible_sessions()
            .iter()
            .map(|s| s.launcher_pid)
            .collect::<Vec<_>>(),
        vec![1, 2],
        "follow-up row should sit at the top"
    );

    // Cursor on the follow-up row (index 0 == pid 1), as Enter would find it.
    d.app.table_state.select(Some(0));

    // Clearing the follow-up (the Enter/focus path) drops pid 1 to plain idle,
    // so it re-sorts below pid 2 — but the cursor must follow pid 1 there, not
    // stay at index 0 and land on pid 2.
    d.app.clear_follow_up(key);

    assert_eq!(d.app.selected_pid(), Some(1), "cursor should follow pid 1");
    assert_eq!(
        d.selected(),
        Some(1),
        "pid 1 re-sorted to index 1, and the cursor moved with it"
    );
}

// =============================================================================
// Tabs, and reaping departed windows
// =============================================================================

#[test]
fn tab_ids_resolved_from_cache_local_only() {
    use crate::state::HostId;
    use crate::terminal::TabId;

    let mut d = TestDashboard::new(120, 15);
    let mut local = session(1, "/home/test/a", SessionStatus::Idle);
    local.tab_id = None; // launcher no longer resolves it
    let mut remote = session(2, "/home/test/b", SessionStatus::Idle);
    remote.host = HostId("box".into());
    remote.tab_id = None;
    // set_sessions seeds the local row's (launch_id → window) binding, as a live
    // spawn would; the remote row has no pool_session, so it resolves to no local
    // window and is never queued for a snapshot.
    d.set_sessions(vec![local, remote]);

    // Window 100 (local pid 1) is unresolved; the remote row's window is never
    // resolved locally, so it isn't queued for a snapshot.
    assert_eq!(
        d.app.unresolved_local_tab_windows(),
        vec![WindowId::from(100)]
    );

    // A warm cache fills the local row's tab id and leaves the remote one None.
    d.app
        .window_tab_cache
        .insert(WindowId::from(100), TabId::from(9));
    d.app.fill_tab_ids_from_cache();
    assert_eq!(d.app.sessions[0].tab_id, Some(TabId::from(9)));
    assert_eq!(d.app.sessions[1].tab_id, None);
    // Now resolved → no snapshot needed next reload.
    assert!(d.app.unresolved_local_tab_windows().is_empty());
}

#[test]
fn newly_failed_windows_fires_once_on_transition() {
    use super::FlagKey;
    use std::collections::HashMap;

    let mut d = TestDashboard::new(120, 10);
    let failed = session(1, "/home/test/a", SessionStatus::FailedToStart);
    // Seed the held window's binding (a dashboard-spawned launch that then failed
    // still recorded its window), so it resolves through `window_id_for_session`.
    d.set_sessions(vec![failed.clone()]);

    // Fresh row (no prior status) → queued.
    let prev: HashMap<FlagKey, SessionStatus> = HashMap::new();
    let got = d
        .app
        .newly_failed_windows(&prev, std::slice::from_ref(&failed));
    assert_eq!(got, vec![WindowId::from(100)]);

    // Starting → FailedToStart transition → queued.
    let prev: HashMap<FlagKey, SessionStatus> =
        [(super::flag_key(&failed), SessionStatus::Starting)].into();
    let got = d
        .app
        .newly_failed_windows(&prev, std::slice::from_ref(&failed));
    assert_eq!(got, vec![WindowId::from(100)]);

    // Already FailedToStart last reload → not re-queued (focus fires once).
    let prev: HashMap<FlagKey, SessionStatus> =
        [(super::flag_key(&failed), SessionStatus::FailedToStart)].into();
    assert!(
        d.app
            .newly_failed_windows(&prev, std::slice::from_ref(&failed))
            .is_empty()
    );
}

#[test]
fn reap_departed_windows_reaps_only_on_floating_backend() {
    // A row that departs without a clean kill (its state file vanished) leaves a
    // held exited pane. On a floating-sessions backend (zellij) it's an invisible
    // leak, so its window is queued for `close_window`; on kitty the held window
    // stays as forensics and nothing is reaped. A still-live row is never touched.
    let mut d = TestDashboard::new(120, 10);
    let gone = session(1, "/home/test/a", SessionStatus::Idle);
    let alive = session(2, "/home/test/b", SessionStatus::Active);
    // `set_sessions` seeds each local row's (launch_id → window_id) binding.
    d.set_sessions(vec![gone.clone(), alive.clone()]);
    // `gone` departs; `alive` stays in the fresh session set.
    d.app.sessions.retain(|s| s.launcher_pid == 2);

    // Kitty (floating_sessions = false): nothing reaped, bindings intact.
    d.app.capabilities.floating_sessions = false;
    assert!(
        d.app
            .reap_departed_windows(&[gone.clone(), alive.clone()])
            .is_empty()
    );
    assert_eq!(d.app.window_bindings.len(), 2);

    // zellij (floating_sessions = true): the departed row's pane (pid 1 * 100) is
    // reaped and its binding dropped; the live row is untouched.
    d.app.capabilities.floating_sessions = true;
    assert_eq!(
        d.app.reap_departed_windows(&[gone.clone(), alive.clone()]),
        vec![WindowId::from(100u64)]
    );
    assert_eq!(
        d.app.window_id_for_session(&alive),
        Some(WindowId::from(200u64))
    );
    // Binding dropped → the token-bearing departed row resolves to nothing.
    assert!(d.app.window_id_for_session(&gone).is_none());
    assert_eq!(d.app.window_bindings.len(), 1);
}

#[test]
fn reap_never_touches_a_hand_launched_rows_own_pane() {
    // A token-less (hand-launched) row has no binding; its window id is the
    // launcher's self-report — the USER'S own pane, not one the dashboard
    // created. Even on a floating-sessions backend its departure must reap
    // nothing: closing it would destroy the user's pane and scrollback.
    let mut d = TestDashboard::new(120, 10);
    let mut hand = session(3, "/home/test/c", SessionStatus::Idle);
    hand.launch_id = None;
    hand.window_id = Some(WindowId::from(300u64));
    d.app.sessions.clear();
    d.app.capabilities.floating_sessions = true;
    assert!(d.app.reap_departed_windows(&[hand]).is_empty());
}

#[test]
fn switching_ssh_to_tower_preserves_the_legacy_window_and_its_binding() {
    use crate::backend::{Backend, ConnState, RemoteBackend, Transport};
    use crate::state::{HostId, WindowBinding};

    const CHILD: &str = "CM_TEST_TOWER_LEGACY_WINDOW";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::switching_ssh_to_tower_preserves_the_legacy_window_and_its_binding",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(crate::tower::FLAG, "1")
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_RUNTIME_DIR", dir.path().join("run"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    // Only the UI is under test; entering without polling prevents any SSH dial.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let mut d = TestDashboard::new(120, 10);
    d.app.capabilities.floating_sessions = true;
    let host = HostId("fixture".into());
    let remote = RemoteBackend::connect(
        Transport::Ssh {
            target: "fixture.invalid".into(),
            local_sock: Default::default(),
            options: vec![],
            forwards: vec![],
            clipboard: false,
            tower: true,
        },
        host.clone(),
    );
    remote.simulate_link_for_tests(ConnState::Connected, false);
    d.app.backends.push(Backend::Remote(remote));

    let binding = WindowBinding {
        window_id: WindowId::from(777u64),
        host: host.0.clone(),
        launcher_pid: 7,
        token: "legacy".into(),
        attach_id: Some("attempt".into()),
        terminal: d.app.terminal_identity.clone(),
    };
    d.app.seed_window_bindings(vec![binding.clone()]);
    let old = LauncherState {
        host,
        pool_session: Some("legacy".into()),
        window_id: None,
        ..session(7, "/fixture", SessionStatus::Idle)
    };
    assert!(
        d.app
            .reap_departed_windows(std::slice::from_ref(&old))
            .is_empty()
    );
    d.app.write_window_bindings_file();
    assert_eq!(
        d.app.last_bindings.borrow().as_deref(),
        Some(std::slice::from_ref(&binding))
    );
    assert_eq!(d.app.window_id_for_session(&old), Some(binding.window_id));
}

#[test]
fn reap_departed_windows_covers_remote_attach_pane() {
    use crate::state::HostId;
    // A remote row whose pool session died (the mirror dropped it) leaves the
    // local ssh-attach pane held; reap closes it and drops the attach binding. No
    // backend is configured for "box" here, so `backend_for` falls back to the
    // always-Connected local backend — the genuine-death path (a live but
    // *disconnected* host is skipped instead, so a transient blip keeps the row).
    let mut d = TestDashboard::new(120, 10);
    d.app.capabilities.floating_sessions = true;
    let mut s = session(1, "/srv/proj", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-1".into());
    s.window_id = None; // a pooled launcher has no local window of its own
    d.app.record_window_binding(
        HostId("box".into()),
        "cm-1".into(),
        WindowId::from(777u64),
        "attempt",
    );
    // The row has departed: it's absent from the fresh session set.
    assert!(d.app.sessions.is_empty());
    assert_eq!(
        d.app.reap_departed_windows(std::slice::from_ref(&s)),
        vec![WindowId::from(777u64)]
    );
    assert!(d.app.window_bindings.is_empty());
}

#[test]
fn seed_preserves_tower_panes_on_a_pooled_host_named_local() {
    use crate::state::{HostId, WindowBinding};

    let mut d = TestDashboard::new(120, 10);
    d.app.terminal_identity = Some("zellij:here".into());
    d.app.capabilities.floating_sessions = true;
    let host = HostId::local();
    let binding = |pid, window: u64, token: &str, terminal: &str| WindowBinding {
        launcher_pid: pid,
        window_id: WindowId::from(window),
        token: token.into(),
        attach_id: Some(format!("attach-{token}")),
        host: host.0.clone(),
        terminal: Some(terminal.into()),
    };
    let mine = binding(0x8000_0001, 101, "ag-here", "zellij:here");
    let foreign = binding(0x8000_0002, 202, "ag-there", "zellij:there");
    d.app
        .seed_window_bindings(vec![mine.clone(), foreign.clone()]);
    assert_eq!(
        d.app.window_bindings.window_for(&host, &mine.token),
        Some(&mine.window_id)
    );
    assert_eq!(
        d.app.window_bindings.attach_id_for(&host, &mine.token),
        mine.attach_id.as_deref()
    );
    assert!(
        d.app
            .window_bindings
            .window_for(&host, &foreign.token)
            .is_none()
    );
    assert_eq!(d.app.foreign_bindings, vec![foreign]);
    assert!(d.app.reap_window_queue.is_empty());
}

#[test]
fn seed_queues_dead_local_binding_pane_for_reap() {
    use crate::state::{HostId, WindowBinding};
    // At startup the binding seed drops a local binding whose launcher pid is dead
    // (a previous dashboard's crashed launcher). On a floating-sessions backend
    // that dropped window is a leaked held pane and must be queued for the run
    // loop to close; on kitty it's dropped without reaping. Live-local and remote
    // bindings are kept and never reaped at seed time.
    let dead_pid = 2_000_000_000u32; // above any real pid_max on either OS
    assert!(!crate::state::is_process_alive(dead_pid));
    let entries = vec![
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(321u64),
            host: HostId::local().0,
            launcher_pid: dead_pid,
            token: "L-dead".into(),
            terminal: None,
        },
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(322u64),
            host: HostId::local().0,
            launcher_pid: std::process::id(), // live → kept
            token: "L-live".into(),
            terminal: None,
        },
        WindowBinding {
            attach_id: None,
            window_id: WindowId::from(777u64),
            host: "box".into(),
            launcher_pid: dead_pid, // remote pid, dead locally, but kept unconditionally
            token: "cm-1".into(),
            terminal: None,
        },
    ];

    // Floating backend: the dead local pane is queued; live + remote survive.
    let mut d = TestDashboard::new(120, 10);
    d.app.capabilities.floating_sessions = true;
    d.app.seed_window_bindings(entries.clone());
    assert_eq!(d.app.reap_window_queue, vec![WindowId::from(321u64)]);
    assert_eq!(d.app.window_bindings.len(), 2);

    // Kitty backend: the dead local binding is still dropped, but not reaped.
    let mut d2 = TestDashboard::new(120, 10);
    d2.app.capabilities.floating_sessions = false;
    d2.app.seed_window_bindings(entries);
    assert!(d2.app.reap_window_queue.is_empty());
    assert_eq!(d2.app.window_bindings.len(), 2);
}

// =============================================================================
// The follow-up and needs-input flags
// =============================================================================

#[test]
fn marking_needs_input_keeps_cursor_on_the_session() {
    let mut d = TestDashboard::new(120, 15);
    // Four idle sessions keep insertion order (equal updated_at, stable sort).
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::Idle),
        session(4, "/home/test/d", SessionStatus::Idle),
    ]);

    // Select the 2nd session and mark it needs-input.
    d.press(KeyCode::Char('j'));
    assert_eq!(d.app.selected_pid(), Some(2));
    d.press(KeyCode::Char('i'));

    // End state is needs-attention: pid 2 floats up to the attention tier and the
    // cursor rides up with it, so the user stays on the session they just flagged.
    assert!(d.app.is_follow_up(&(crate::state::HostId::local(), 2)));
    assert_eq!(d.app.selected_pid(), Some(2));
    assert_eq!(
        d.selected(),
        Some(0),
        "pid 2 floated to the top attention tier and the cursor followed it"
    );
}

#[test]
fn clearing_needs_input_advances_cursor_to_next_session() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::Idle),
        session(4, "/home/test/d", SessionStatus::Idle),
    ]);

    // Flag pid 2; it floats to the top attention tier and the cursor follows.
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Char('i'));
    assert_eq!(d.app.selected_pid(), Some(2));
    // Order is now [2, 1, 3, 4]; pid 1 sits just below the flagged row.

    // Clearing needs-input (end state not attention) drops pid 2 back to idle.
    // The cursor doesn't follow it down — it lands on what was the *next* row.
    d.press(KeyCode::Char('i'));
    assert!(!d.app.is_follow_up(&(crate::state::HostId::local(), 2)));
    assert_eq!(d.app.selected_pid(), Some(1));
}

#[test]
fn clearing_needs_input_on_last_row_moves_to_previous() {
    let mut d = TestDashboard::new(120, 15);
    // An approval outranks a follow-up, so the flagged row sits *below* it as the
    // last visible row — exercising the next→prev fallback on clear.
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::WaitingForApproval),
        session(2, "/home/test/b", SessionStatus::Idle),
    ]);
    d.app.update_flags(
        super::flag_key(&d.app.sessions[1]),
        Cursor::HoldIndex,
        |f| f.follow_up = true,
    );

    // Select the flagged last row (order is [1, 2]).
    d.app.table_state.select(Some(1));
    assert_eq!(d.app.selected_pid(), Some(2));

    // Clear it: no session below, so the cursor falls back to the previous one.
    d.press(KeyCode::Char('i'));
    assert!(!d.app.is_follow_up(&(crate::state::HostId::local(), 2)));
    assert_eq!(d.app.selected_pid(), Some(1));
}

// =============================================================================
// Jumps, search, and the sort-invalidation rule
// =============================================================================

#[test]
fn gg_jumps_to_top() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(2, "/home/test/b", SessionStatus::Active),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);

    // Move to bottom
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(2));

    // gg: jump to top
    d.press(KeyCode::Char('g'));
    d.press(KeyCode::Char('g'));
    assert_eq!(d.selected(), Some(0));
}

#[test]
fn shift_g_jumps_to_bottom() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(2, "/home/test/b", SessionStatus::Active),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);

    assert_eq!(d.selected(), Some(0));
    d.press(KeyCode::Char('G'));
    assert_eq!(d.selected(), Some(2));
}

#[test]
fn search_mode_filters() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session_with_prompt(1, "/home/test/alpha", SessionStatus::Active, "fix the auth"),
        session_with_prompt(2, "/home/test/beta", SessionStatus::Active, "add tests"),
        session(3, "/home/test/gamma", SessionStatus::Idle),
    ]);

    // Enter search mode
    d.press(KeyCode::Char('/'));
    assert_eq!(d.app.input_mode, InputMode::Search);

    // Type "auth" - should live-filter
    d.press(KeyCode::Char('a'));
    d.press(KeyCode::Char('u'));
    d.press(KeyCode::Char('t'));
    d.press(KeyCode::Char('h'));
    assert_eq!(d.app.visible_sessions().len(), 1);

    // Enter to lock filter
    d.press(KeyCode::Enter);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert_eq!(d.app.search_filter, Some("auth".to_string()));
    assert_eq!(d.app.visible_sessions().len(), 1);

    // Esc clears the filter
    d.press(KeyCode::Esc);
    assert!(d.app.search_filter.is_none());
    assert_eq!(d.app.visible_sessions().len(), 3);
}

#[test]
fn search_matches_every_displayed_name() {
    let mut d = TestDashboard::new(160, 20);
    let mut renamed = session(1, "/work/project", SessionStatus::Idle);
    renamed.name = Some("Renamed workflow".into());
    let mut auto_title =
        session_with_prompt(2, "/work/project", SessionStatus::Idle, "Latest request");
    auto_title.first_prompt = Some("Original task".into());
    let generated = session(3, "/work/project", SessionStatus::Idle);
    d.app
        .random_names
        .insert(super::flag_key(&generated), "mellow-koala".into());
    let indexed = session(5, "/work/project", SessionStatus::Idle);
    d.app
        .session_indexes
        .entry(indexed.host.clone())
        .or_default()
        .by_session_id
        .insert(indexed.session_id.clone().unwrap(), "Indexed title".into());
    d.set_sessions(vec![
        renamed,
        auto_title,
        generated,
        session(4, "/work/project", SessionStatus::Idle),
        indexed,
    ]);

    let out = d.render();
    for (pid, name) in [
        (1, "Renamed workflow"),
        (2, "Original task"),
        (3, "mellow-koala"),
        (4, "session-4"),
        (5, "Indexed title"),
    ] {
        assert!(
            out.contains(name),
            "name must be visible before searching: {name}"
        );
        d.press(KeyCode::Char('/'));
        for c in name.to_ascii_uppercase().chars() {
            d.press(KeyCode::Char(c));
        }
        assert_eq!(
            d.app.visible_len(),
            1,
            "search must find visible name: {name}"
        );
        assert_eq!(d.app.selected_pid(), Some(pid));
        d.press(KeyCode::Esc);
    }
}

#[test]
fn search_backspace_on_empty_input_exits() {
    let mut d = TestDashboard::new(120, 15);
    d.app.set_status("Keep this notification".into(), true);
    d.press(KeyCode::Char('/'));

    assert!(d.press(KeyCode::Backspace).is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.search_input.is_empty());
    assert!(d.app.search_filter.is_none());
    assert!(d.render().contains("Keep this notification"));
}

#[test]
fn search_backspace_only_exits_when_input_was_already_empty() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/work/café", SessionStatus::Idle),
        session(2, "/work/project", SessionStatus::Idle),
    ]);
    d.press(KeyCode::Char('/'));
    d.press(KeyCode::Char('é'));
    assert_eq!(d.app.visible_len(), 1);

    // Backspace at the start of a nonempty query must keep search open.
    d.press(KeyCode::Home);
    d.press(KeyCode::Backspace);
    assert_eq!(d.app.input_mode, InputMode::Search);
    assert_eq!(d.app.search_input.text(), "é");
    assert_eq!(d.app.visible_len(), 1);

    // Deleting the final character clears the filter but keeps editing open.
    d.press(KeyCode::End);
    d.press(KeyCode::Backspace);
    assert_eq!(d.app.input_mode, InputMode::Search);
    assert!(d.app.search_input.is_empty());
    assert!(d.app.search_filter.is_none());
    assert_eq!(d.app.visible_len(), 2);

    d.press(KeyCode::Backspace);
    assert_eq!(d.app.input_mode, InputMode::Normal);
}

#[test]
fn search_reopening_clears_the_previous_filter_with_the_input() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/work/alpha", SessionStatus::Idle),
        session(2, "/work/beta", SessionStatus::Idle),
    ]);
    d.press(KeyCode::Char('/'));
    for c in "alpha".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(d.app.visible_len(), 1);

    d.press(KeyCode::Char('/'));
    assert_eq!(d.app.input_mode, InputMode::Search);
    assert!(d.app.search_input.is_empty());
    assert!(d.app.search_filter.is_none());
    assert_eq!(d.app.visible_len(), 2);
    assert_eq!(d.selected(), Some(0));

    d.press(KeyCode::Char('b'));
    assert_eq!(d.app.visible_len(), 1);
    assert_eq!(d.app.selected_pid(), Some(2));
}

/// Clearing the filter makes the list a different list, so the cursor goes back
/// to the top. `ClearSearch` used to be the one search path that forgot — its
/// sibling handlers each called `reset_selection()` by hand — leaving the cursor
/// on an index that now named an unrelated session. `set_search_filter` owns the
/// policy now (`Cursor::Top`), so every handler gets it.
#[test]
fn clearing_the_search_filter_returns_the_cursor_to_the_top() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session_with_prompt(1, "/home/test/alpha", SessionStatus::Active, "aaa one"),
        // The unmatched row sits *between* the two matches, so the filtered
        // list is not a prefix of the full one and index 1 genuinely changes
        // meaning when the filter drops.
        session_with_prompt(2, "/home/test/beta", SessionStatus::Active, "zzz two"),
        session_with_prompt(3, "/home/test/gamma", SessionStatus::Active, "aab three"),
    ]);

    // Filter to the two `aa` rows and lock it in.
    d.press(KeyCode::Char('/'));
    for c in "aa".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert_eq!(d.app.visible_sessions().len(), 2);

    // Put the cursor on the second match.
    d.app.table_state.select(Some(1));
    let filtered_pid = d.app.selected_pid();

    // Esc clears the filter: the list grows back to three, so index 1 now names
    // a different session than it did a moment ago.
    d.press(KeyCode::Esc);
    assert!(d.app.search_filter.is_none());
    assert_eq!(d.app.visible_sessions().len(), 3);
    assert_eq!(
        d.app.table_state.selected(),
        Some(0),
        "clearing the filter resets the cursor rather than leaving a stale index"
    );
    assert_ne!(
        d.app.nth_visible(1).map(|s| s.launcher_pid),
        filtered_pid,
        "index 1 means a different session now — which is why holding it was a bug"
    );
}

/// `mark_dirty` may only run once a mutation has landed, because every cursor
/// policy *resolves* the visible order and so re-caches it under the freshly
/// bumped version. `reload_sessions` used to invalidate before swapping
/// `sessions`, which re-cached the pre-reload index list as current; the next
/// read then indexed the new, shorter Vec with an old index and panicked. This
/// replays that exact sequence.
#[test]
fn invalidating_before_the_rows_change_would_cache_the_stale_order() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::Idle),
    ]);
    let _ = d.app.visible_sessions(); // a frame drew the list: the cache is warm

    // `reload_sessions`' shape: collect, swap, *then* invalidate. A session that
    // exited leaves one fewer row and — on a plain reload — bumps nothing else.
    let fresh = vec![session(1, "/home/test/a", SessionStatus::Idle)];
    let _prev = std::mem::replace(&mut d.app.sessions, fresh);
    d.app.mark_dirty(Cursor::HoldIndex);

    let visible = d.app.visible_sessions();
    assert_eq!(
        visible.len(),
        1,
        "the visible order must describe the rows that exist now"
    );
    assert_eq!(visible[0].launcher_pid, 1);
    assert_eq!(
        d.app.table_state.selected(),
        Some(0),
        "clamped to the new len"
    );
}

/// The `mark_dirty` contract itself: the cursor argument is what decides where
/// the selection lands across a re-sort, and the two answers are genuinely
/// different. Driven by mutating `flags` directly, so the only thing under test
/// is the cursor policy — `update_flags` would apply one of its own.
#[test]
fn mark_dirty_cursor_decides_where_the_selection_lands() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::Idle),
    ]);
    let pid_at = |d: &TestDashboard, i: usize| d.app.nth_visible(i).map(|s| s.launcher_pid);
    assert_eq!(pid_at(&d, 2), Some(3), "pid 3 starts at the bottom");
    d.app.table_state.select(Some(2));

    // Pin the bottom row so it floats to the top — a re-sort under the cursor.
    // Straight into `flags`, so the version is untouched until `mark_dirty`.
    let pin = |d: &mut TestDashboard| {
        d.app
            .flags
            .entry((crate::state::HostId::local(), 3))
            .or_default()
            .pinned = true;
    };
    let unpin = |d: &mut TestDashboard| {
        d.app.flags.remove(&(crate::state::HostId::local(), 3));
    };

    pin(&mut d);
    d.app.mark_dirty(Cursor::FollowSession);
    assert_eq!(
        d.app.selected_pid(),
        Some(3),
        "FollowSession rides the row to its new rank"
    );
    assert_eq!(d.app.table_state.selected(), Some(0));

    // Same mutation, the other policy: the index stays and whatever re-sorted
    // into it comes to the cursor.
    unpin(&mut d);
    d.app.mark_dirty(Cursor::HoldIndex);
    d.app.table_state.select(Some(2));
    let _ = d.app.visible_sessions(); // warm the order cache, as a frame would
    pin(&mut d);
    d.app.mark_dirty(Cursor::HoldIndex);
    assert_eq!(d.app.table_state.selected(), Some(2), "HoldIndex holds it");
    assert_eq!(
        d.app.selected_pid(),
        pid_at(&d, 2),
        "…so the cursor now names whichever session slid into that slot"
    );
    assert_ne!(d.app.selected_pid(), Some(3), "which is not the pinned one");

    // And Top ignores both.
    d.app.mark_dirty(Cursor::Top);
    assert_eq!(d.app.table_state.selected(), Some(0));
}

fn picker_input_text(app: &super::App) -> &str {
    app.picker.as_ref().expect("picker").picker.input.text()
}

/// The path the workdir picker's cursor is on — what a bare Enter would launch.
fn workdir_highlighted(app: &super::App) -> String {
    let p = &app.picker.as_ref().expect("picker").picker;
    let filtered = p.filtered();
    assert!(!filtered.is_empty(), "picker has no rows");
    p.items[filtered[p.cursor.min(filtered.len() - 1)]]
        .payload
        .clone()
        .unwrap_or_default()
}

/// A dashboard with three hosts to cycle with `Ctrl-h` — this machine plus two
/// remotes, each serving its own recent list out of the per-host cache (as it
/// would after a `ListRecentDirs` came back). Unconnected on purpose: the
/// picker's list is cache-first precisely so a host switch never waits on a
/// round trip (§9).
fn dashboard_with_three_hosts(
    local: &[&str],
    box_dirs: &[&str],
    cloud_dirs: &[&str],
) -> TestDashboard {
    use crate::backend::{Backend, RemoteBackend};
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = local.iter().map(|s| s.to_string()).collect();
    for (name, dirs) in [("box", box_dirs), ("cloud", cloud_dirs)] {
        let host = HostId(name.into());
        d.app
            .backends
            .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
                host.clone(),
                Vec::new(),
            )));
        d.app
            .recent_dirs_cache
            .insert(host, dirs.iter().map(|s| s.to_string()).collect());
    }
    d
}

fn press_ctrl(d: &mut TestDashboard, c: char) {
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
}

fn workdir_visible_paths(app: &super::App) -> Vec<String> {
    let p = &app.picker.as_ref().expect("picker").picker;
    p.filtered()
        .into_iter()
        .map(|i| p.items[i].payload.clone().unwrap_or_default())
        .collect()
}

// =============================================================================
// The workdir picker
// =============================================================================

#[test]
fn shift_o_enters_workdir_picker() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/myproj", SessionStatus::Active)]);

    let action = d.press(KeyCode::Char('O'));
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Picker);
    // Filter input is empty so the full recent-cwds list stays visible.
    assert!(picker_input_text(&d.app).is_empty());

    for c in "~/myproj".chars() {
        d.press(KeyCode::Char(c));
    }
    let action = d.press(KeyCode::Enter);
    match action {
        // The path travels in the host-canonical `~` form (§3) — the *host*
        // expands it, so the dashboard never needs to know any machine's home.
        Some(Action::NewSessionSplit { cwd, .. }) => {
            assert_eq!(cwd, "~/myproj");
        }
        _ => panic!("expected NewSessionSplit action, got {:?}", action),
    }
    assert_eq!(d.app.input_mode, InputMode::Normal);
}

#[test]
fn workdir_picker_can_be_edited() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    // Filter input starts empty; type "~/b".
    for c in "~/b".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(picker_input_text(&d.app), "~/b");

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/b"),
        _ => panic!("expected NewSessionSplit"),
    }
}

/// The picker submits the host-canonical form, but its *validation* runs against
/// the real filesystem — and `Path::is_dir` doesn't expand a `~` (nothing here
/// is a shell). So a typed `~/foo` has to be expanded before the check, or every
/// tilde path would be rejected as "not a directory".
#[test]
fn workdir_picker_validates_the_expanded_path() {
    let mut d = TestDashboard::new(120, 15);
    // Only the real, expanded path "exists".
    d.app.dir_exists = |p| p == "/home/test/foo";

    d.press(KeyCode::Char('O'));
    for c in "~/foo".chars() {
        d.press(KeyCode::Char(c));
    }
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/foo"),
        other => panic!("tilde path should validate and launch, got {other:?}"),
    }

    // And a path that genuinely doesn't exist is still rejected, with the
    // picker left open so the user can correct it.
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |p| p == "/home/test/foo";
    d.press(KeyCode::Char('O'));
    for c in "~/nope".chars() {
        d.press(KeyCode::Char(c));
    }
    assert!(d.press(KeyCode::Enter).is_none());
    assert_eq!(d.app.input_mode, InputMode::Picker);
}

#[test]
fn workdir_picker_esc_cancels() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.press(KeyCode::Char('O'));
    // Input starts empty, so a single Esc cancels the picker immediately.
    let action = d.press(KeyCode::Esc);
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.picker.is_none());
}

/// The clear-then-cancel Esc that every filtering picker has is wrong here: the
/// workdir picker's text is a path the user typed, not a view of a list that is
/// still sitting there, so the first Esc has nothing to restore it from. Someone
/// reaching for Esc to dismiss the popup got a silently emptied field instead.
/// Free input cancels on the first press (`Picker::handle_key`).
#[test]
fn workdir_picker_esc_cancels_without_eating_the_typed_path() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.press(KeyCode::Char('O'));
    for c in "~/proj".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.text(), "~/proj");

    let action = d.press(KeyCode::Esc);
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(
        d.app.picker.is_none(),
        "a non-empty path must not turn Esc into a clear"
    );
}

#[test]
fn workdir_picker_submits_the_canonical_form() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    // Clear pre-seeded text with Ctrl-U, then type "~/foo"
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "~/foo".chars() {
        d.press(KeyCode::Char(c));
    }

    let action = d.press(KeyCode::Enter);
    match action {
        // Unchanged, not expanded: the host owns the expansion (§3).
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/foo"),
        _ => panic!("expected NewSessionSplit"),
    }
}

#[test]
fn canonicalize_typed_workdir_home_prefixes_a_bare_name() {
    use super::canonicalize_typed_workdir;
    assert_eq!(canonicalize_typed_workdir("sys"), "~/sys");
    assert_eq!(canonicalize_typed_workdir("/var/log"), "/var/log");
    assert_eq!(canonicalize_typed_workdir("~/foo"), "~/foo");
    assert_eq!(canonicalize_typed_workdir("./src"), "./src");
    assert_eq!(canonicalize_typed_workdir("foo/bar"), "foo/bar");
    assert_eq!(canonicalize_typed_workdir("  src  "), "~/src");
}

#[test]
fn workdir_match_quality_orders_exact_then_prefix_then_substring() {
    use super::workdir_match_quality;
    assert!(
        workdir_match_quality("sys", "~/sys") > workdir_match_quality("sys", "~/.system-config")
    );
    assert!(
        workdir_match_quality("/var/log", "/var/log")
            > workdir_match_quality("/var/log", "/var/log/archive")
    );
    assert!(
        workdir_match_quality("/var/log", "/var/log/archive")
            > workdir_match_quality("sys", "~/.system-config")
    );
}

#[test]
fn workdir_picker_lists_recent_cwds() {
    let mut d = TestDashboard::new(120, 15);
    // The list arrives host-canonical from the backend, so what's stored, what's
    // shown, and what's submitted are all one string (§3).
    d.app.recent_cwds = vec!["~/alpha".to_string(), "/tmp/work".to_string()];
    d.press(KeyCode::Char('O'));
    let picker = &d.app.picker.as_ref().unwrap().picker;
    assert_eq!(picker.items.len(), 2);
    assert_eq!(picker.items[0].primary, "~/alpha");
    assert_eq!(picker.items[1].primary, "/tmp/work");
    assert_eq!(picker.items[0].payload.as_deref(), Some("~/alpha"));
}

/// Opening the picker over a session is nearly always "another one of these",
/// so the cursor starts on that row's cwd and a bare Enter launches it — rather
/// than on the most-recent dir, which is the same directory only when the
/// focused row happens to be the newest launch.
#[test]
fn workdir_picker_starts_on_the_focused_sessions_cwd() {
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = vec!["~/alpha".to_string(), "~/beta".to_string()];
    d.set_sessions(vec![session(1, "~/beta", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/beta"),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn workdir_picker_starts_with_the_focused_sessions_agent_and_host() {
    use crate::{agent::AgentKind, state::HostId};

    for host in [HostId::local(), HostId("box".into())] {
        let mut d = dashboard_with_three_hosts(
            &["~/alpha", "~/beta"],
            &["~/gamma", "~/beta"],
            &["~/delta"],
        );
        d.app.new_session_agent = AgentKind::Claude;
        d.app.extra_prefs.host_order = Some(vec!["cloud".into(), "box".into(), "local".into()]);
        let mut selected = session(1, "~/beta", SessionStatus::Active);
        selected.host = host.clone();
        selected.agent = AgentKind::Codex;
        let mut other = session(2, "~/alpha", SessionStatus::Idle);
        other.agent = AgentKind::Kimi;
        d.set_sessions(vec![other, selected.clone()]);
        d.app.reselect(&super::flag_key(&selected));

        d.press(KeyCode::Char('O'));
        assert_eq!(workdir_highlighted(&d.app), "~/beta");
        assert!(picker_input_text(&d.app).is_empty());
        assert!(matches!(&d.app.picker.as_ref().unwrap().kind,
            super::PickerKind::Workdir { agent: AgentKind::Codex, host: chosen, worktree: None, .. }
            if chosen == &host));
        d.press_ctrl(KeyCode::Char('o'));
        let out = d.render();
        assert!(
            out.contains(&format!("Selected: Codex · {}", host.0)),
            "{out}"
        );
        assert!(out.contains("Directory: ~/beta"), "{out}");
        assert_eq!(d.app.new_session_agent, AgentKind::Claude);
        assert_eq!(d.app.default_host_or_local(), HostId("cloud".into()));
    }
}

/// The focused directory is usable before the host inventory arrives.
#[tokio::test(start_paused = true)]
async fn workdir_picker_first_open_selects_cwd_after_delayed_reply() {
    use crate::agent::AgentKind;
    use crate::backend::{Backend, test_support};
    use crate::protocol::{ClientFrame, ServerFrame};
    use crate::state::HostId;
    use std::time::Duration;

    let mut d = TestDashboard::new(120, 15);
    let host = HostId("box".into());
    let (remote, mut peer) = test_support::connected(host.clone());
    d.app.backends.push(Backend::Remote(remote));
    let mut selected = session(1, "~/beta", SessionStatus::Active);
    selected.host = host.clone();
    selected.agent = AgentKind::Codex;
    selected.pool_session = Some("cm-1".into());
    d.set_sessions(vec![selected]);

    d.press(KeyCode::Char('O'));
    let (request, reply) = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .expect("picker must request the host's recent directories");
    let ClientFrame::ListRecentDirs { req_id } = request else {
        panic!("expected directory request")
    };
    assert_eq!(workdir_highlighted(&d.app), "~/beta");
    assert!(
        matches!(d.press(KeyCode::Enter), Some(Action::ValidateWorkdir {
        agent: AgentKind::Codex, host: chosen, cwd, ..
    }) if chosen == host && cwd == "~/beta")
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    reply
        .send(ServerFrame::RecentDirs {
            req_id,
            cwds: vec!["~/alpha".into(), "~/beta".into()],
        })
        .unwrap();
    tokio::task::yield_now().await;
    assert!(d.app.poll_operations());
    assert_eq!(workdir_highlighted(&d.app), "~/beta");

    d.press(KeyCode::Esc);
    d.press(KeyCode::Char('O'));
    assert_eq!(workdir_highlighted(&d.app), "~/beta");
    assert!(peer.is_empty(), "reopening should use the cached inventory");
}

/// A session launched by hand (`miao launch claude .`) recorded an absolute cwd
/// on its state file, while the picker's rows are host-canonical (§3). Both
/// sides collapse before the match, or the preselect would work only for rows
/// this picker launched.
#[test]
fn workdir_picker_preselect_matches_an_absolute_session_cwd() {
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = vec!["~/alpha".to_string(), "~/beta".to_string()];
    d.set_sessions(vec![session(1, "/home/test/beta/", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/beta"),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
}

#[test]
fn workdir_picker_offers_the_focused_directory_when_absent_from_recents() {
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = vec!["~/alpha".to_string(), "~/beta".to_string()];
    d.set_sessions(vec![session(1, "/var/log/archive", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    match d.press(KeyCode::Enter) {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "/var/log/archive"),
        other => panic!("expected NewSessionSplit, got {other:?}"),
    }
    assert_eq!(d.app.recent_cwds, ["~/alpha", "~/beta"]);
}

#[test]
fn workdir_picker_offers_the_focused_directory_only_on_its_host() {
    use crate::state::HostId;
    let mut d = dashboard_with_three_hosts(&["~/alpha"], &["~/gamma"], &["~/delta"]);
    let mut s = session(1, "~/beta", SessionStatus::Active);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-1".to_string());
    d.set_sessions(vec![s]);

    d.press(KeyCode::Char('O'));
    assert_eq!(workdir_highlighted(&d.app), "~/beta");
    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_visible_paths(&d.app), ["~/delta"]);
    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_visible_paths(&d.app), ["~/alpha"]);
    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_highlighted(&d.app), "~/beta");
}

/// The pin follows the user, not the host. Cycling `Ctrl-h` onto a host that
/// lacks the pinned dir falls back to the top of that host's list *without*
/// disturbing the pin, so cycling on to one that does have it lands back on it
/// — an intermediate host the user only passed through can't silently rewrite
/// the choice.
#[test]
fn workdir_picker_pin_survives_a_host_without_the_dir() {
    let mut d = dashboard_with_three_hosts(
        &["~/other", "~/aaa"],
        &["~/bbb", "~/ccc"],
        &["~/bbb", "~/aaa"],
    );
    d.set_sessions(vec![session(1, "~/aaa", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    assert_eq!(workdir_highlighted(&d.app), "~/aaa");

    // Host B has no ~/aaa, so the cursor falls to the top of its list.
    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_highlighted(&d.app), "~/bbb");

    // Host C has it again — and it wins over B's top row, which the user never
    // chose.
    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_highlighted(&d.app), "~/aaa");
}

/// Moving the cursor is the one gesture that names a directory, so it takes the
/// pin over from the focused row's cwd and the next host switch restores *that*.
#[test]
fn workdir_picker_cursor_movement_repins() {
    let mut d = dashboard_with_three_hosts(&["~/other", "~/aaa"], &["~/other", "~/aaa"], &[]);
    d.set_sessions(vec![session(1, "~/aaa", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    assert_eq!(workdir_highlighted(&d.app), "~/aaa");
    // Down wraps from the last row back to the top.
    d.press(KeyCode::Down);
    assert_eq!(workdir_highlighted(&d.app), "~/other");

    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_highlighted(&d.app), "~/other");
}

/// Typing names a *filter*, not a directory — and `Ctrl-h` clears the input on
/// its way through — so a filter that happened to highlight something else
/// leaves the pin where it was.
#[test]
fn workdir_picker_typing_does_not_repin() {
    let mut d = dashboard_with_three_hosts(&["~/other", "~/aaa"], &["~/other", "~/aaa"], &[]);
    d.set_sessions(vec![session(1, "~/aaa", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    for c in "other".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(workdir_highlighted(&d.app), "~/other");

    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_highlighted(&d.app), "~/aaa");
}

/// The pin is taken from the focused row even when *this* host's list has no
/// such dir: it records which directory is wanted, and each host answers
/// separately whether it has one.
#[test]
fn workdir_picker_pins_a_cwd_the_current_host_does_not_list() {
    let mut d = dashboard_with_three_hosts(&["~/other"], &["~/bbb", "~/aaa"], &[]);
    d.set_sessions(vec![session(1, "~/aaa", SessionStatus::Active)]);

    d.press(KeyCode::Char('O'));
    assert_eq!(workdir_highlighted(&d.app), "~/aaa");

    press_ctrl(&mut d, 'h');
    assert_eq!(workdir_highlighted(&d.app), "~/aaa");
}

#[test]
fn workdir_picker_selects_recent_over_free_input() {
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = vec![
        "/home/test/alpha".to_string(),
        "/home/test/beta".to_string(),
    ];
    d.press(KeyCode::Char('O'));
    // Clear the pre-seed so both recents match.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    // Highlight the second recent via Down arrow, then Enter.
    d.press(KeyCode::Down);
    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "/home/test/beta"),
        _ => panic!("expected NewSessionSplit"),
    }
}

#[test]
fn workdir_picker_free_input_when_no_match() {
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = vec!["/home/test/alpha".to_string()];
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    // Type a path that matches no recent — it becomes the only row.
    for c in "/var/log".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(workdir_visible_paths(&d.app), vec!["/var/log"]);

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "/var/log"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
}

#[test]
fn workdir_picker_bare_name_launches_home_relative_when_no_match() {
    // A bare name is `~/name`, not cwd-relative — that's how `sys` avoids
    // Linux `/sys` when the dashboard's cwd is `/`.
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |p| p == "/home/test/src";
    d.app.recent_cwds = vec!["/home/test/alpha".to_string()];
    d.press(KeyCode::Char('O'));
    for c in "src".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(workdir_visible_paths(&d.app), vec!["~/src"]);

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/src"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
}

#[test]
fn workdir_picker_dot_slash_launches_cwd_relative() {
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |p| p == "./src";
    d.app.recent_cwds = vec!["/home/test/alpha".to_string()];
    d.press(KeyCode::Char('O'));
    for c in "./src".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(workdir_visible_paths(&d.app), vec!["./src"]);

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "./src"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
}

#[test]
fn workdir_picker_filter_match_beats_raw_typed_text() {
    // Typing a filter fragment ("sys") must launch the highlighted recent
    // (~/.system-config), not the raw text — even when a directory named `sys`
    // exists in the process cwd. A bare name is `~/sys`, so Linux `/sys` and
    // a leftover `./sys` do not rank as candidates; the typed row still
    // appears, last, so Enter takes the recent.
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |p| p == "/home/test/.system-config" || p == "sys" || p == "/sys";
    d.app.recent_cwds = vec!["~/.system-config".to_string()];
    d.press(KeyCode::Char('O'));
    for c in "sys".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(
        workdir_visible_paths(&d.app),
        vec!["~/.system-config", "~/sys"]
    );

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/.system-config"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
    assert_eq!(d.app.input_mode, InputMode::Normal);

    // The typed row is still on the list; Down + Enter tries it and errors.
    d.press(KeyCode::Char('O'));
    for c in "sys".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Down);
    assert!(d.press(KeyCode::Enter).is_none());
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(
        d.app
            .picker
            .as_ref()
            .unwrap()
            .picker
            .error
            .as_deref()
            .unwrap()
            .contains("~/sys")
    );
}

#[test]
fn workdir_picker_existing_typed_dir_ranks_with_recents() {
    // The typed path is not in history but exists, and the query also
    // substring-matches a recent: both rows show, the existing typed dir
    // ranks first (basename exact), Enter takes it.
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |p| p == "/home/test/sys" || p == "/home/test/.system-config";
    d.app.recent_cwds = vec!["~/.system-config".to_string()];
    d.press(KeyCode::Char('O'));
    for c in "sys".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(
        workdir_visible_paths(&d.app),
        vec!["~/sys", "~/.system-config"]
    );

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "~/sys"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
}

#[test]
fn workdir_picker_literal_path_beats_substring_recent() {
    // A typed string that already names a directory ranks above a recent it
    // merely prefixes (`/var/log` vs `/var/log/archive`).
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |p| p == "/var/log";
    d.app.recent_cwds = vec!["/var/log/archive".to_string()];
    d.press(KeyCode::Char('O'));
    for c in "/var/log".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(
        workdir_visible_paths(&d.app),
        vec!["/var/log", "/var/log/archive"]
    );

    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "/var/log"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
}

#[test]
fn workdir_picker_rejects_nonexistent_directory() {
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |_| false;
    d.press(KeyCode::Char('O'));
    for c in "/does/not/exist".chars() {
        d.press(KeyCode::Char(c));
    }
    let action = d.press(KeyCode::Enter);
    // No launch; the picker stays open and shows an inline error.
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Picker);
    let picker = &d.app.picker.as_ref().unwrap().picker;
    assert!(picker.error.is_some());
    assert!(picker.error.as_deref().unwrap().contains("/does/not/exist"));

    // Editing the input clears the error.
    d.press(KeyCode::Backspace);
    assert!(d.app.picker.as_ref().unwrap().picker.error.is_none());
}

#[test]
fn workdir_picker_navigation_overrides_literal_typed_path() {
    // Even when the typed text is a valid directory, explicit Up/Down to a
    // recent honors the highlight.
    let mut d = TestDashboard::new(120, 15);
    d.app.dir_exists = |_| true;
    d.app.recent_cwds = vec![
        "/home/test/alpha".to_string(),
        "/home/test/beta".to_string(),
    ];
    d.press(KeyCode::Char('O'));
    for c in "/home".chars() {
        d.press(KeyCode::Char(c));
    }
    // Typed `/home` exists, so it ranks first; then the two recents. Down
    // twice to the second recent, then Enter.
    assert_eq!(
        workdir_visible_paths(&d.app),
        vec!["/home", "/home/test/alpha", "/home/test/beta"]
    );
    d.press(KeyCode::Down);
    d.press(KeyCode::Down);
    let action = d.press(KeyCode::Enter);
    match action {
        Some(Action::NewSessionSplit { cwd, .. }) => assert_eq!(cwd, "/home/test/beta"),
        _ => panic!("expected NewSessionSplit, got {:?}", action),
    }
}

#[test]
fn tab_completion_cycles_through_matches() {
    let test_root = std::env::temp_dir().join("captain-miao-test-completion");
    let _ = std::fs::remove_dir_all(&test_root);
    std::fs::create_dir_all(test_root.join("alpha")).unwrap();
    std::fs::create_dir_all(test_root.join("apple")).unwrap();
    std::fs::create_dir_all(test_root.join("apricot")).unwrap();
    std::fs::create_dir_all(test_root.join("banana")).unwrap();

    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    // Clear pre-seed and type "<test_root>/a".
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let prefix = format!("{}/a", test_root.display());
    for c in prefix.chars() {
        d.press(KeyCode::Char(c));
    }

    // First Tab: completes to first match (alpha)
    d.press(KeyCode::Tab);
    assert!(
        picker_input_text(&d.app).ends_with("alpha/"),
        "got {:?}",
        picker_input_text(&d.app)
    );

    // Second Tab: cycles to apple
    d.press(KeyCode::Tab);
    assert!(picker_input_text(&d.app).ends_with("apple/"));

    // Third Tab: cycles to apricot
    d.press(KeyCode::Tab);
    assert!(picker_input_text(&d.app).ends_with("apricot/"));

    // Fourth Tab: wraps around to alpha (all three share the "a" prefix, and
    // since the current text no longer matches any candidate, we snap back to
    // the first).
    d.press(KeyCode::Tab);
    assert!(picker_input_text(&d.app).ends_with("alpha/"));

    let _ = std::fs::remove_dir_all(&test_root);
}

// =============================================================================
// Directory marks and the emoji picker
// =============================================================================

#[test]
fn session_name_displayed() {
    // Width chosen so the last-prompt column (elastic, after the fixed 45-cell
    // name column + 36-cell detail panel) still has room for the full prompt.
    let mut d = TestDashboard::new(160, 12);
    d.set_sessions(vec![
        session_with_prompt(
            1,
            "/home/test/proj",
            SessionStatus::Active,
            "fix the auth bug in login",
        ),
        session(2, "/home/test/other", SessionStatus::Active),
    ]);
    let out = d.render();
    assert!(
        out.contains("fix the auth bug"),
        "should show prompt as auto-title"
    );
    // Sessions without a prompt and no random_names entry (set_sessions
    // bypasses reload_sessions) fall through to the `session-{pid}` literal.
    assert!(
        out.contains("session-2"),
        "should show pid-keyed fallback name"
    );
}

#[test]
fn space_i_opens_dir_edit_popup() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('i'));
    assert_eq!(d.app.input_mode, InputMode::DirEdit);
    let state = d
        .app
        .dir_edit
        .as_ref()
        .expect("dir-edit popup should be open");
    assert_eq!(state.cwd, "/home/test/proj");
}

#[test]
fn dir_edit_opens_focused_on_custom_text() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Custom
    );
}

#[test]
fn dir_edit_enter_persists_override_and_closes() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    // Type a label so the override is observably distinct from the path's
    // default. (Saving with empty text is also a valid override — meaning
    // "use the default emoji" — but is harder to assert against.)
    d.press(KeyCode::Char('p'));
    d.press(KeyCode::Char('y'));
    d.press(KeyCode::Enter);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.dir_edit.is_none());
    let mark = d
        .app
        .directory_marks
        .get("/home/test/proj")
        .expect("an override should have been written");
    assert_eq!(mark.icon, "py");
    assert!(!mark.color.is_empty());
}

#[test]
fn dir_edit_esc_cancels_without_saving() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    d.press(KeyCode::Char('x'));
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.dir_edit.is_none());
    assert!(
        d.app.directory_marks.is_empty(),
        "esc should not have persisted anything"
    );
}

#[test]
fn dir_edit_tab_cycles_custom_color() {
    let mut d = TestDashboard::new(120, 22);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    // Initial focus is the custom-text input (so the user can start typing
    // immediately on `Space c`).
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Custom
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Color
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Custom
    );
}

#[test]
fn dir_edit_ctrl_e_opens_emoji_picker_from_icon_field() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    // Ctrl-E from the icon field opens the searchable emoji picker. The editor
    // state stays alive underneath so the pick has somewhere to land.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(matches!(
        d.app.picker.as_ref().unwrap().kind,
        super::PickerKind::Emoji
    ));
    assert!(
        d.app.dir_edit.is_some(),
        "editor state should persist under the picker"
    );
}

#[test]
fn dir_edit_ctrl_e_ignored_when_color_focused() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    d.press(KeyCode::Tab); // move focus off the icon field onto Color
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Color
    );
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    // The picker is only reachable from the icon field.
    assert_eq!(d.app.input_mode, InputMode::DirEdit);
    assert!(d.app.picker.is_none());
}

#[test]
fn emoji_picker_filter_and_select_sets_icon_and_returns_to_editor() {
    let rocket = emojis::get("\u{1F680}").unwrap().as_str();
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    // Filter by name down to the rocket, then submit.
    for c in "rocket".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    // Submitting drops the emoji into the icon field and returns to the editor
    // (not the normal view) so the user can still pick a color / save.
    assert_eq!(d.app.input_mode, InputMode::DirEdit);
    assert!(d.app.picker.is_none());
    assert_eq!(d.app.dir_edit.as_ref().unwrap().custom.text(), rocket);
    // And saving from the editor persists that emoji as the directory icon.
    d.press(KeyCode::Enter);
    let mark = d
        .app
        .directory_marks
        .get("/home/test/proj")
        .expect("an override should have been written");
    assert_eq!(mark.icon, rocket);
}

#[test]
fn emoji_picker_renders_search_and_named_rows() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    // Filter so a known emoji name is on-screen regardless of list length.
    for c in "rocket".chars() {
        d.press(KeyCode::Char(c));
    }
    let out = d.render();
    assert!(out.contains("Emoji"), "picker title should render");
    assert!(out.contains("rocket"), "filtered emoji name should render");
}

#[test]
fn emoji_picker_cancel_returns_to_editor_without_changing_icon() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    d.press(KeyCode::Char('x')); // a label the user typed before opening the picker
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(d.app.input_mode, InputMode::Picker);
    // Esc with an empty filter cancels the picker back into the editor.
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::DirEdit);
    assert!(d.app.picker.is_none());
    // The pre-existing icon text is untouched.
    assert_eq!(d.app.dir_edit.as_ref().unwrap().custom.text(), "x");
}

#[test]
fn dir_edit_jk_in_custom_inserts_text_and_tab_leaves() {
    // j/k must stay typeable inside the custom-text row — otherwise users
    // can never leave via the same vim keys, and common labels like "jvm"
    // or "k8s" would be impossible to enter.
    let mut d = TestDashboard::new(120, 22);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Custom
    );
    d.press(KeyCode::Char('j'));
    d.press(KeyCode::Char('k'));
    assert_eq!(d.app.dir_edit.as_ref().unwrap().custom.text(), "jk");
    // Tab leaves the row even when text is present.
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Color
    );
}

#[test]
fn dir_edit_custom_text_capped_at_max_chars() {
    let mut d = TestDashboard::new(120, 22);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    // Push 6 ASCII chars; only the first ICON_SLOT_WIDTH (2 cells) survive — the
    // cap is the slot the icon column reserves, so what the editor accepts is
    // exactly what fits without clipping.
    for c in ['a', 'b', 'c', 'd', 'e', 'f'] {
        d.press(KeyCode::Char(c));
    }
    use unicode_width::UnicodeWidthStr;
    let custom = d.app.dir_edit.as_ref().unwrap().custom.text();
    assert_eq!(custom, "ab");
    assert_eq!(
        custom.width(),
        super::format::ICON_SLOT_WIDTH,
        "the editor's cap must be the icon slot, or a legal mark won't fit its \
         own fixed-width column"
    );
}

/// ^n/^p switch rows alongside Tab and the arrows. They are what the pickers
/// bind for the same motion, and `TextInput` deliberately leaves them alone so
/// the list around it can have them — including from *inside* the text field,
/// which is the case that would otherwise trap the user in it.
#[test]
fn dir_edit_ctrl_n_p_switch_rows() {
    let mut d = TestDashboard::new(120, 22);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Custom
    );
    d.press_ctrl(KeyCode::Char('n'));
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Color
    );
    d.press_ctrl(KeyCode::Char('p'));
    assert_eq!(
        d.app.dir_edit.as_ref().unwrap().focus,
        super::DirEditFocus::Custom
    );
    // The text field never sees them, so nothing was typed on the way.
    assert!(d.app.dir_edit.as_ref().unwrap().custom.is_empty());
}

/// The colour palette is inert while the mark is an emoji — a colour emoji font
/// paints its own hues — so the editor says so instead of leaving the user to
/// conclude the colour keys are broken. It has to say it in the **default**
/// case too: the derived mark is always an emoji, so an untouched directory
/// opens straight into it.
#[test]
fn dir_edit_says_the_color_is_inert_for_an_emoji_icon() {
    let mut d = TestDashboard::new(120, 22);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Active)]);
    d.app.open_dir_edit();
    let out = d.render();
    assert!(out.contains("no effect on emoji"), "{out}");

    // A text icon is what the palette actually reaches, so the caveat goes away
    // as soon as one is typed — it tracks the icon, it isn't a fixture.
    d.press(KeyCode::Char('a'));
    d.press(KeyCode::Char('b'));
    let out = d.render();
    assert!(!out.contains("no effect on emoji"), "{out}");
}

// =============================================================================
// Capability gates: move-to-tab and capture
// =============================================================================

#[test]
fn t_returns_fetch_tabs_action() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);

    let action = d.press(KeyCode::Char('t'));
    assert!(matches!(action, Some(Action::FetchTabsForMove(w)) if w == WindowId::from(100)));
}

#[test]
fn t_disabled_when_move_to_tab_unsupported() {
    let mut d = TestDashboard::new(120, 15);
    // Simulate a backend (zellij) that can't reparent a pane across tabs.
    d.app.capabilities.move_to_tab = false;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);

    let action = d.press(KeyCode::Char('t'));
    assert!(
        action.is_none(),
        "t should produce no action when unsupported"
    );
    assert!(d.app.status_is_error);
    assert!(
        d.app
            .status_msg
            .as_deref()
            .unwrap_or("")
            .contains("not supported by this terminal backend"),
        "expected an unsupported-backend status, got {:?}",
        d.app.status_msg
    );
}

/// A backend that can't read a window (Ghostty) must say so in the preview
/// panel and must not arm the auto-refresh timer. Both matter: the fetch loop
/// treats a *failed* capture as evidence the binding is stale, so leaving the
/// call to fail would feed that inference on every tick for every live session.
#[test]
fn preview_reports_a_backend_that_cannot_capture() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);

    // Capable backend (kitty, the test default): the row is simply waiting.
    assert_eq!(d.app.preview_placeholder(), "(loading…)");
    d.app.preview_window_id = d.app.selected_window_id();
    d.app.preview_fetched_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
    assert!(
        d.app
            .wants_preview_auto_refresh(std::time::Duration::from_secs(3))
    );

    d.app.capabilities.capture = false;
    assert!(
        d.app.preview_placeholder().contains("no preview"),
        "expected the placeholder to name the limitation, got {:?}",
        d.app.preview_placeholder()
    );
    assert!(
        !d.app
            .wants_preview_auto_refresh(std::time::Duration::from_secs(3)),
        "auto-refresh must not fire on a backend that cannot capture"
    );
}

/// Every preview affordance has to disappear together with the capture it
/// depends on — otherwise `R` claims a refresh the fetch loop then declines, and
/// `?` advertises four scroll keys for a panel that never holds a scrollable
/// line.
#[test]
fn preview_keys_are_hidden_when_the_backend_cannot_capture() {
    // Supported (kitty, the test default): `R` refreshes and `?` lists the keys.
    let mut d = TestDashboard::new(120, 44);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.press(KeyCode::Char('R'));
    assert!(!d.app.status_is_error, "{:?}", d.app.status_msg);
    d.press(KeyCode::Char('?'));
    let help = d.render();
    assert!(help.contains("refresh preview now"), "{help}");
    assert!(help.contains("scroll preview up"), "{help}");

    // Ghostty: the row still exists and still focuses, but nothing about the
    // preview is offered.
    let mut d = TestDashboard::new(120, 44);
    d.app.capabilities.capture = false;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let action = d.press(KeyCode::Char('R'));
    assert!(
        action.is_none(),
        "R should produce no action when unsupported"
    );
    assert!(d.app.status_is_error);
    assert!(
        d.app
            .status_msg
            .as_deref()
            .unwrap_or("")
            .contains("no way to read a window"),
        "expected an unsupported-backend status, got {:?}",
        d.app.status_msg
    );
    d.press(KeyCode::Char('?'));
    let help = d.render();
    assert!(!help.contains("refresh preview now"), "{help}");
    assert!(!help.contains("scroll preview up"), "{help}");
    // The panel toggle stays: the placeholder is worth reading once, and worth
    // reclaiming the rows from afterwards.
    assert!(help.contains("toggle preview panel"), "{help}");
}

/// The capture gate is the *last* resort: a foreign, detached or unbound row
/// has a more specific thing to say, and those must keep saying it.
#[test]
fn more_specific_preview_placeholders_beat_the_capture_gate() {
    let mut d = TestDashboard::new(120, 15);
    d.app.capabilities.capture = false;

    let mut s = session(1, "/home/test/a", SessionStatus::Active);
    s.window_id = None;
    s.launch_id = None;
    d.set_sessions(vec![s]);
    assert_eq!(d.app.preview_placeholder(), "(no window to preview)");

    d.set_sessions(vec![]);
    assert_eq!(d.app.preview_placeholder(), "(no session selected)");
}

#[test]
fn help_overlay_hides_move_tab_when_unsupported() {
    // Supported (kitty, the test default): the move-tab row is present.
    let mut d = TestDashboard::new(120, 44);
    d.press(KeyCode::Char('?'));
    assert!(
        d.render().contains("move window to another tab"),
        "supported backend should list the move-tab hint"
    );

    // Unsupported (zellij): the row is dropped entirely.
    let mut d = TestDashboard::new(120, 44);
    d.app.capabilities.move_to_tab = false;
    d.press(KeyCode::Char('?'));
    assert!(
        !d.render().contains("move window to another tab"),
        "unsupported backend should omit the move-tab hint"
    );
}

// =============================================================================
// The tab picker
// =============================================================================

#[test]
fn tab_picker_navigation() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);

    d.app.open_move_tab_picker(
        WindowId::from(100),
        vec![
            TabInfo {
                id: TabId::from(1),
                title: "Tab 1".to_string(),
                window_count: 2,
                is_focused: true,
            },
            TabInfo {
                id: TabId::from(2),
                title: "Tab 2".to_string(),
                window_count: 1,
                is_focused: false,
            },
        ],
    );
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert_eq!(picker_cursor(&d.app), 0);

    // Navigate down through arrow keys (j would be a filter char).
    d.press(KeyCode::Down);
    assert_eq!(picker_cursor(&d.app), 1);

    // Navigate to [New Tab]
    d.press(KeyCode::Down);
    assert_eq!(picker_cursor(&d.app), 2);

    // Wrap around
    d.press(KeyCode::Down);
    assert_eq!(picker_cursor(&d.app), 0);

    // Select tab 1
    let action = d.press(KeyCode::Enter);
    assert!(matches!(action, Some(Action::MoveWindow(ref w, ref t))
        if *w == WindowId::from(100) && *t == TabTarget::Existing(TabId::from(1))));
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.picker.is_none());
}

#[test]
fn tab_picker_new_tab() {
    let mut d = TestDashboard::new(120, 20);

    d.app.open_move_tab_picker(
        WindowId::from(100),
        vec![TabInfo {
            id: TabId::from(1),
            title: "Tab 1".to_string(),
            window_count: 2,
            is_focused: true,
        }],
    );
    // Navigate to [New Tab] (index 1)
    d.press(KeyCode::Down);

    let action = d.press(KeyCode::Enter);
    assert!(matches!(action, Some(Action::MoveWindow(ref w, ref t))
        if *w == WindowId::from(100) && *t == TabTarget::New));
}

#[test]
fn tab_picker_cancel() {
    let mut d = TestDashboard::new(120, 20);

    d.app.open_move_tab_picker(
        WindowId::from(100),
        vec![TabInfo {
            id: TabId::from(1),
            title: "Tab 1".to_string(),
            window_count: 2,
            is_focused: true,
        }],
    );

    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.picker.is_none());
}

#[test]
fn tab_picker_filters() {
    let mut d = TestDashboard::new(120, 20);
    d.app.open_move_tab_picker(
        WindowId::from(100),
        vec![
            TabInfo {
                id: TabId::from(1),
                title: "Editor".to_string(),
                window_count: 1,
                is_focused: true,
            },
            TabInfo {
                id: TabId::from(2),
                title: "Shell".to_string(),
                window_count: 1,
                is_focused: false,
            },
            TabInfo {
                id: TabId::from(3),
                title: "Browser".to_string(),
                window_count: 1,
                is_focused: false,
            },
        ],
    );

    // Filter by typing — "she" matches only "Shell".
    for c in "she".chars() {
        d.press(KeyCode::Char(c));
    }
    let active = d.app.picker.as_ref().unwrap();
    assert_eq!(active.picker.filtered().len(), 1);

    // Selecting the single remaining match should move to tab 2.
    let action = d.press(KeyCode::Enter);
    assert!(matches!(action, Some(Action::MoveWindow(ref w, ref t))
        if *w == WindowId::from(100) && *t == TabTarget::Existing(TabId::from(2))));
}

/// A *filtering* picker keeps clear-then-cancel: the text only narrows a list
/// that is still there, so the first Esc costs nothing and the second is under
/// the same finger. Only `free_input` pickers cancel outright.
#[test]
fn tab_picker_esc_clears_filter_before_closing() {
    let mut d = TestDashboard::new(120, 20);
    d.app.open_move_tab_picker(
        WindowId::from(100),
        vec![TabInfo {
            id: TabId::from(1),
            title: "Tab 1".to_string(),
            window_count: 1,
            is_focused: true,
        }],
    );

    d.press(KeyCode::Char('x'));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.text(), "x");

    // First Esc clears the filter, picker stays open.
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(d.app.picker.as_ref().unwrap().picker.input.is_empty());

    // Second Esc closes the picker.
    d.press(KeyCode::Esc);
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.picker.is_none());
}

fn picker_cursor(app: &super::App) -> usize {
    app.picker.as_ref().expect("picker").picker.cursor
}

// =============================================================================
// Layout: wide, narrow, and the detail panel
// =============================================================================

#[test]
fn search_footer_shown() {
    let mut d = TestDashboard::new(120, 10);
    d.press(KeyCode::Char('/'));
    d.press(KeyCode::Char('t'));
    d.press(KeyCode::Char('e'));
    let out = d.render();
    assert!(out.contains("/ te"), "should show search input in footer");
    assert!(out.contains("Esc"), "should show cancel hint");
}

#[test]
fn leader_which_key_footer_shown() {
    let mut d = TestDashboard::new(120, 10);
    // Pressing the leader surfaces the available continuations in the footer.
    d.press(KeyCode::Char(' '));
    assert!(!d.app.pending_prefix.is_empty());
    let out = d.render();
    assert!(
        out.contains("toggles"),
        "which-key should list the toggle prefix"
    );
    assert!(
        out.contains("restart"),
        "which-key should list leader options"
    );
}

#[test]
fn g_then_other_key_cancels_without_running_the_key() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(2, "/home/test/b", SessionStatus::Active),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);

    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(1));

    // An unknown g sequence consumes its second key, like a Space sequence.
    d.press(KeyCode::Char('g'));
    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(1));
    // The prefix is cleared, so the next standalone j navigates normally.
    d.press(KeyCode::Char('j'));
    assert_eq!(d.selected(), Some(2));
}

#[test]
fn preview_panel_always_renders() {
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    // Preview is always shown when width >= 80
    let out = d.render();
    assert!(
        out.contains("Terminal Preview"),
        "should always show preview panel title"
    );
}

#[test]
fn preview_panel_shows_content() {
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.app.preview_text = Some("$ hello world\nsome output here".to_string());
    d.app.preview_window_id = Some(WindowId::from(100));

    let out = d.render();
    assert!(
        out.contains("Terminal Preview"),
        "should show preview panel title"
    );
    assert!(out.contains("hello world"), "should show preview content");
}

#[test]
fn preview_panel_hidden_on_short_terminal() {
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let out = d.render();
    assert!(
        !out.contains("Terminal Preview"),
        "should hide preview on short terminals"
    );
}

#[test]
fn wide_layout_name_column_is_fixed_max_width_with_aligned_truncation() {
    use super::format::truncate_str;
    // The Name column is a fixed max-width column — `name_truncate` (35) + 10
    // headroom = 45 by default — and the title is truncated to that *same* width,
    // so an over-long title ends in an ellipsis right at the column edge. Last
    // prompt is the elastic column that yields the remaining width.
    let mut d = TestDashboard::new(140, 12);
    let mut s = session(1, "/home/test/proj", SessionStatus::Active);
    let long = "a-really-long-session-title-that-exceeds-the-max-width-by-a-lot";
    s.name = Some(long.into());
    s.last_prompt = Some("do the thing and then wait for review".into());
    d.set_sessions(vec![s]);
    let out = d.render();

    assert!(!d.app.narrow_layout, "width 140 stays in the wide layout");
    // The title is truncated to the 45-cell column (name_truncate + 10) and ends
    // in an ellipsis exactly at the column edge.
    let truncated = truncate_str(long, 45);
    assert!(
        truncated.ends_with('…'),
        "sanity: the title exceeds the column"
    );
    assert!(
        out.contains(&truncated),
        "title truncates to the column's max width, ellipsis at the edge"
    );
    assert!(
        !out.contains(long),
        "the full over-long title is never shown"
    );
    // Last prompt is still present (elastic) but on a tighter viewport it yields.
    assert!(
        out.contains("do the thing"),
        "last prompt shares the leftover width"
    );
}

#[test]
fn detail_model_appends_effort_only_when_reported() {
    for width in [60, 140] {
        let mut d = TestDashboard::new(width, 30);
        for effort in [None, Some("high"), Some(""), Some("  "), Some("low")] {
            let mut s = session(1, "/project", SessionStatus::Active);
            s.model = Some("claude-opus-4-8".into());
            s.effort = effort.map(str::to_owned);
            // The same serialized state reaches local and remote dashboards;
            // absent effort remains compatible with older launchers.
            let wire = serde_json::to_value(&s).unwrap();
            if effort.is_none() {
                assert!(wire.get("effort").is_none());
            }
            d.set_sessions(vec![serde_json::from_value(wire).unwrap()]);
            let out = d.render();
            let model_line = out.lines().find(|line| line.contains("Model")).unwrap();
            let suffix = effort.filter(|e| !e.trim().is_empty());
            if let Some(effort) = suffix {
                assert!(
                    model_line.contains(&format!("Opus 4.8 ({effort})")),
                    "{out}"
                );
            } else {
                assert!(model_line.contains("Opus 4.8"), "{out}");
                assert!(!model_line.contains('('), "{out}");
            }
        }
    }
}

#[test]
fn narrow_layout_stacks_panels_and_trims_columns() {
    // A body at or below `narrow_max_width` (90) drops the side-by-side layout
    // for the vertical stack, trims the table to status / icon / name, and shows
    // the compact four-field detail panel.
    let mut d = TestDashboard::new(60, 30);
    let mut s = session(1, "/home/test/proj", SessionStatus::Active);
    s.name = Some("mytitle".into());
    s.model = Some("claude-opus-4-8".into());
    s.last_prompt = Some("do the thing".into());
    d.set_sessions(vec![s]);
    let out = d.render();

    assert!(
        d.app.narrow_layout,
        "60-col body should use the narrow layout"
    );
    // The session title is still shown in the trimmed table.
    assert!(out.contains("mytitle"), "name column survives the trim");
    // Wide-only table columns are dropped.
    assert!(
        !out.contains("Last prompt"),
        "narrow layout drops the last-prompt column"
    );
    assert!(
        !out.contains("Ctx"),
        "narrow layout drops the context column"
    );
    // The compact detail panel shows agent / model and the checkout, not the
    // record fields. Those open with `Space t s`.
    assert!(out.contains("Agent"), "detail keeps the Agent field");
    assert!(out.contains("Model"), "detail keeps the Model field");
    assert!(
        out.contains("reading"),
        "the checkout shows a spinner: {out}"
    );
    assert!(
        !out.contains("Context"),
        "context moved to the session record"
    );
    assert!(
        !out.contains("Updated"),
        "updated moved to the session record"
    );
    assert!(
        !out.contains("First prompt"),
        "compact detail drops first-prompt"
    );
    assert!(!out.contains("PID"), "compact detail drops the PID line");
}

/// An empty context reading means two different things, and both views that
/// show one have to say which. On a backend that reports a total, empty is "the
/// first turn hasn't landed" and a number is coming; on Reasonix — which
/// persists no context total at all (`AgentCapabilities::context_tokens`) —
/// nothing is ever coming, and a cell that never fills reads as a session
/// stalled before its first reply.
#[test]
fn a_backend_that_reports_no_context_total_says_so_instead_of_pending() {
    let render = |agent: crate::agent::AgentKind, cols: u16| {
        let mut d = TestDashboard::new(cols, 20);
        let mut s = session(1, "/home/test/proj", SessionStatus::Active);
        s.agent = agent;
        s.context_tokens = None;
        d.set_sessions(vec![s]);
        d.render()
    };
    // The wide table's `Ctx` column: blank while Claude has yet to report…
    let claude = render(crate::agent::AgentKind::Claude, 120);
    assert!(
        !claude.contains("n/a"),
        "a pending total leaves the column blank: {claude}"
    );
    // …and marked on the backend that will never report one.
    let reasonix = render(crate::agent::AgentKind::Reasonix, 120);
    assert!(
        reasonix.contains("n/a"),
        "a backend with no context total to give must not read as pending: {reasonix}"
    );

    // The narrow layout drops that column. The same distinction lives in the
    // session record: an em dash pends, `n/a` doesn't.
    let record = |agent: crate::agent::AgentKind| {
        let mut d = TestDashboard::new(80, 24);
        let mut s = session(1, "/home/test/proj", SessionStatus::Active);
        s.agent = agent;
        s.context_tokens = None;
        d.set_sessions(vec![s]);
        d.press_toggle('s');
        d.render()
    };
    let claude_record = record(crate::agent::AgentKind::Claude);
    assert!(
        claude_record.contains("Context") && !claude_record.contains("n/a"),
        "the session record pends with an em dash: {claude_record}"
    );
    let reasonix_record = record(crate::agent::AgentKind::Reasonix);
    assert!(
        reasonix_record.contains("Context") && reasonix_record.contains("n/a"),
        "…and says so when nothing is coming: {reasonix_record}"
    );
}

/// Grok (and any backend that persists a window) still shows the used-token
/// count in the table, matching Claude. The window belongs in the detail
/// panel as `used/window`, not as a percentage of the 4-wide Ctx cell.
#[test]
fn a_known_context_window_stays_an_absolute_count_in_the_table() {
    let grok = || {
        let mut s = session(1, "/home/test/proj", SessionStatus::Active);
        s.agent = crate::agent::AgentKind::Grok;
        s.context_tokens = Some(350_960);
        s.context_window = Some(500_000);
        s
    };

    // The table stays the used count. The window is in the session record,
    // not the side panel.
    let mut wide = TestDashboard::new(160, 40);
    wide.set_sessions(vec![grok()]);
    let out = wide.render();
    assert!(
        !out.contains("70%"),
        "a known window is not a percentage in the table: {out}"
    );
    assert!(
        out.contains("350k"),
        "the table cell is the used count, same as Claude: {out}"
    );
    assert!(
        !out.contains("350k/500k"),
        "the side panel does not carry the window: {out}"
    );
    wide.press_toggle('s');
    let record = wide.render();
    assert!(
        record.contains("350k/500k"),
        "the session record shows used over the window: {record}"
    );

    let mut narrow = TestDashboard::new(80, 24);
    narrow.set_sessions(vec![grok()]);
    narrow.press_toggle('s');
    let narrow_out = narrow.render();
    assert!(
        narrow_out.contains("350k/500k"),
        "the session record keeps used/window: {narrow_out}"
    );
    assert!(
        !narrow_out.contains("70%"),
        "nor does the record fall back to a percentage: {narrow_out}"
    );
}

#[test]
fn wide_layout_keeps_full_columns_and_detail() {
    // Wide enough that the name column and the detail panel still leave the
    // elastic last-prompt column room for its full header. The header is one
    // row; where a field such as the pid sits inside the panel is not part of
    // this check.
    let mut d = TestDashboard::new(160, 20);
    let mut s = session(1, "/home/test/proj", SessionStatus::Active);
    s.last_prompt = Some("do the thing".into());
    d.set_sessions(vec![s]);
    let out = d.render();

    assert!(
        !d.app.narrow_layout,
        "160-col body stays in the wide layout"
    );
    assert!(
        out.lines().any(|line| {
            line.contains("Ctx") && line.contains("Last prompt") && line.contains("Updated")
        }),
        "wide table keeps the full column header: {out}"
    );
    assert!(
        out.contains("do the thing"),
        "the last-prompt column shows the prompt: {out}"
    );
    assert!(
        out.contains("Detail"),
        "the side panel is still there: {out}"
    );
}

/// A pooled session's `TERM` is whatever the client that *created* the pty
/// sent, frozen there for the session's whole life — so a row can be rendering
/// against a terminfo that has nothing to do with the window you are looking at
/// it through, and nothing said so. The session record says so. A value matching
/// this dashboard's own terminfo has nothing to report and draws dim.
/// A worktree row's cwd ends in `.claude/worktrees/<name>`, the one thing
/// telling it apart from its repo and the last thing the eye reaches in a
/// wrapped path. It gets a field of its own — beside the *whole* cwd, not
/// instead of it — and an ordinary row grows no empty `Worktree` field.
#[test]
fn the_detail_panel_names_the_worktree_a_session_sits_in() {
    // Tall enough that the preview doesn't clip the panel above `Dir`, and wide
    // enough that the cwd lands on one line — the assertions below read it whole.
    let mut d = TestDashboard::new(160, 40);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.detail_width = 80;

    let plain = session(1, "/home/miao/code/proj", SessionStatus::Idle);
    // The agent allows a `/` in the name, so the whole remainder is the name.
    let tree = session(
        2,
        "/home/miao/code/proj/.claude/worktrees/feature/auth",
        SessionStatus::Idle,
    );
    d.set_sessions(vec![plain, tree]);

    let select = |d: &mut TestDashboard, pid: u32| {
        let at = d
            .app
            .visible_sessions()
            .iter()
            .position(|s| s.launcher_pid == pid)
            .expect("row is visible");
        d.app.table_state.select(Some(at));
    };

    select(&mut d, 1);
    let out = d.render();
    assert!(out.contains("/home/miao/code/proj"), "{out}");
    assert!(!out.contains("Worktree"), "no worktree, no field: {out}");

    select(&mut d, 2);
    let out = d.render();
    assert!(out.contains("Worktree feature/auth"), "{out}");
    // The new field is *additive*. `Dir` is what you copy into a `cd`, so it
    // stays the whole cwd — tail included — rather than the repo it splits to.
    assert!(
        out.contains("Dir      /home/miao/code/proj/.claude/worktrees/feature/auth"),
        "{out}"
    );
}

#[test]
fn the_detail_panel_shows_the_agent_pid() {
    let mut d = TestDashboard::new(160, 40);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.preview_visible = false;
    let mut s = session(1, "/work", SessionStatus::Idle);
    s.child_pid = Some(4242);
    d.set_sessions(vec![s]);
    let out = d.render();
    assert!(out.contains("PID      4242"), "{out}");

    // Before the launcher reports its child, the field holds a placeholder.
    d.app.sessions[0].child_pid = None;
    let out = d.render();
    assert!(out.contains("PID      —"), "{out}");
}

#[test]
fn the_detail_panel_hides_old_errors_without_erasing_them() {
    let mut d = TestDashboard::new(160, 40);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.preview_visible = false;
    let mut s = session(1, "/work", SessionStatus::Idle);
    s.set_last_error(Some("Provider unavailable".into()));
    d.set_sessions(vec![s]);

    let at = d.app.sessions[0].last_error_at.unwrap();
    assert!(d.app.detail_error(at + 299).is_some());
    assert!(d.app.detail_error(at + 300).is_none());
    assert!(d.app.detail_error(at - 1).is_some(), "tolerate clock skew");
    let out = d.render();
    assert!(out.contains("Last error"), "{out}");
    assert!(out.contains("Provider unavailable"), "{out}");

    // Recent unrelated activity must not prolong the old error's visibility.
    d.app.sessions[0].last_error_at = Some(at - 600);
    d.app.sessions[0].updated_at = at;
    let out = d.render();
    assert!(!out.contains("Last error"), "{out}");
    assert!(!out.contains("Provider unavailable"), "{out}");
    assert!(out.contains("Last prompt"), "{out}");
    assert!(d.app.sessions[0].last_error.is_some());

    // Older launchers supply only the time of the last session update.
    d.app.sessions[0].last_error_at = None;
    assert!(d.app.detail_error(at + 299).is_some());
    assert!(d.app.detail_error(at + 300).is_none());
}

#[test]
fn the_detail_panel_names_the_terminfo_a_session_renders_against() {
    use crate::state::HostId;
    use ratatui::style::Modifier;
    let mut d = TestDashboard::new(160, 20);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.session_detail = true;
    d.app.terminfo = Some("xterm-kitty".into());

    let mut pooled = session(1, "/srv/away", SessionStatus::Idle);
    pooled.host = HostId("box".into());
    pooled.pool_session = Some("cm-away".into());
    // Created from Kitty onto a host with no kitty terminfo: the pool wrapper
    // rewrote it, and every window since has inherited the rewrite.
    pooled.terminfo = Some("xterm-256color".into());
    let remote = crate::backend::RemoteBackend::unconnected_for_tests(
        pooled.host.clone(),
        vec![pooled.clone()],
    );
    remote.simulate_link_for_tests(crate::backend::ConnState::Connected, true);
    d.app.backends.push(crate::backend::Backend::Remote(remote));
    let mut here = session(2, "/home/test/here", SessionStatus::Idle);
    here.terminfo = Some("xterm-kitty".into());
    d.set_sessions(vec![pooled, here]);

    let select = |d: &mut TestDashboard, pid: u32| {
        let at = d
            .app
            .visible_sessions()
            .iter()
            .position(|s| s.launcher_pid == pid)
            .expect("row is visible");
        d.app.table_state.select(Some(at));
    };
    let style_of = |d: &TestDashboard, needle: &str| {
        let buf = d.terminal.backend().buffer();
        let (x, y) = find_cell(buf, needle).unwrap_or_else(|| panic!("{needle} not drawn"));
        buf[(x, y)].style()
    };

    select(&mut d, 1);
    let out = d.render();
    assert!(out.contains("Term"), "the panel carries a Term field");
    assert!(out.contains("xterm-256color"));
    assert!(
        !style_of(&d, "xterm-256color")
            .add_modifier
            .contains(Modifier::DIM),
        "a terminfo that isn't this terminal's stays bright"
    );

    // The same field on a row that renders the way this dashboard does has
    // nothing to report, so it recedes.
    select(&mut d, 2);
    d.render();
    assert!(
        style_of(&d, "xterm-kitty")
            .add_modifier
            .contains(Modifier::DIM),
        "a matching terminfo draws dim"
    );

    // A host too old to send the field says so rather than inventing one.
    let mut unknown = session(3, "/home/test/old", SessionStatus::Idle);
    unknown.terminfo = None;
    d.set_sessions(vec![unknown]);
    select(&mut d, 3);
    let out = d.render();
    assert!(out.contains("Terminfo"));
    assert!(!out.contains("xterm"), "no terminfo invented: {out}");
}

// =============================================================================
// Stealing a held row, and attach-all
// =============================================================================

/// `Enter` on a row another client holds is a *steal*, so it asks. Left to the
/// attach wrapper this was a window that opened, printed libshpool's refusal and
/// closed — the answer arriving where the user isn't looking. The confirm keys
/// on the same bit as the held-elsewhere glyph, so what the row shows and what
/// `Enter` does cannot disagree.
#[test]
fn enter_on_a_row_another_client_holds_offers_the_steal() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let mut held = session(1, "/srv/held", SessionStatus::Idle);
    held.host = HostId("box".into());
    held.pool_session = Some("cm-held".into());
    held.attached = Some(true);
    d.set_sessions(vec![held.clone()]);

    assert!(
        d.app.focus_or_attach(&held).is_none(),
        "the action waits behind the confirm rather than firing"
    );
    let rendered = d.render();
    assert!(rendered.contains("kick it"), "{rendered}");
    let confirm = d.app.confirmation.as_ref().expect("a confirm is armed");
    assert!(
        matches!(
            confirm.payload,
            Some(super::ConfirmAction::Run(Action::AttachRemoteRunning {
                force: true,
                ..
            }))
        ),
        "answering yes must steal, not re-attempt a plain attach"
    );
    assert!(d.app.confirmation.is_some());
    assert_eq!(d.app.input_mode, InputMode::Normal);

    // Free, and unknown, both attach as before — the second matters most: a
    // pool we couldn't read must not put a confirm in front of every row.
    for bit in [Some(false), None] {
        let mut free = session(2, "/srv/free", SessionStatus::Idle);
        free.host = HostId("box".into());
        free.pool_session = Some("cm-free".into());
        free.attached = bit;
        let mut d = TestDashboard::new(120, 12);
        d.set_sessions(vec![free.clone()]);
        assert!(
            matches!(
                d.app.focus_or_attach(&free),
                Some(Action::AttachRemoteRunning { force: false, .. })
            ),
            "attached={bit:?} must attach directly"
        );
        assert!(d.app.confirmation.is_none(), "attached={bit:?}");
    }
}

/// `Space A` takes every detached session it *can* take: the free ones. A row
/// another client holds is skipped rather than stolen — one keypress must not
/// kick a roomful of terminals — and a row that already has a window here has
/// nothing to attach. The unknown-bit row rides with the free ones, matching how
/// `Enter` treats it: attach, and let the pool refuse if it must.
#[test]
fn attach_all_takes_the_free_detached_rows_and_leaves_the_held_ones() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);

    let mut free = session(1, "/srv/free", SessionStatus::Idle);
    free.host = HostId("box".into());
    free.pool_session = Some("cm-free".into());
    free.attached = Some(false);
    let mut unknown = session(2, "/srv/unknown", SessionStatus::Idle);
    unknown.host = HostId("box".into());
    unknown.pool_session = Some("cm-unknown".into());
    unknown.attached = None;
    let mut held = session(3, "/srv/held", SessionStatus::Idle);
    held.host = HostId("box".into());
    held.pool_session = Some("cm-held".into());
    held.attached = Some(true);
    // A local row with a window: nothing detached about it.
    let here = session(4, "/home/miao/here", SessionStatus::Idle);
    d.set_sessions(vec![free, unknown, held.clone(), here]);

    // Reached through the real binding, so the default key is under test too.
    assert!(d.press(KeyCode::Char(' ')).is_none(), "leader is pending");
    let action = d
        .press(KeyCode::Char('A'))
        .expect("Space A produces a batch");
    let Action::AttachAll { targets } = action else {
        panic!("expected AttachAll, got {action:?}");
    };
    let names: Vec<&str> = targets.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(names, vec!["cm-free", "cm-unknown"]);
    assert!(
        targets.iter().all(|(h, _)| h.0 == "box"),
        "each target carries its own host"
    );

    // Only held rows left: nothing to do, and the status points at the steal
    // instead of silently reporting success.
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![held]);
    assert!(d.app.request_attach_all().is_none());
    let status = d.app.status_msg.clone().expect("a status is set");
    assert!(status.contains("another terminal"), "{status}");
    assert!(
        status.contains("Space s"),
        "names the live steal key: {status}"
    );

    // Nothing detached at all reads differently again.
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![session(5, "/home/miao/here", SessionStatus::Idle)]);
    assert!(d.app.request_attach_all().is_none());
    let status = d.app.status_msg.clone().expect("a status is set");
    assert!(status.contains("Nothing to attach"), "{status}");
}

/// A terminfo that isn't this terminal's earns a warning under the value naming
/// what this terminal is — the name to install on the host, which is the remedy
/// however the difference arose. It must not fire when they agree, or on a row
/// whose terminfo we don't know.
#[test]
fn a_foreign_terminfo_warns_and_names_this_terminal() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(160, 20);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.session_detail = true;
    d.app.preview_visible = false;
    d.app.terminfo = Some("xterm-kitty".into());

    let mut downgraded = session(1, "/srv/away", SessionStatus::Idle);
    downgraded.host = HostId("box".into());
    downgraded.pool_session = Some("cm-away".into());
    downgraded.terminfo = Some("xterm-256color".into());
    d.set_sessions(vec![downgraded]);
    d.app.table_state.select(Some(0));
    let out = d.render();
    assert!(
        out.contains("not yours (xterm-kitty)"),
        "the warning must name this terminal: {out}"
    );

    // Same terminfo → nothing to warn about.
    let mut same = session(2, "/srv/other", SessionStatus::Idle);
    same.host = HostId("box".into());
    same.pool_session = Some("cm-other".into());
    same.terminfo = Some("xterm-kitty".into());
    d.set_sessions(vec![same]);
    d.app.table_state.select(Some(0));
    let out = d.render();
    assert!(!out.contains("not yours"), "no warning invented: {out}");

    // Unknown terminfo (a host too old to send it) is not a mismatch — there is
    // nothing to compare, and warning on absence would light up every row
    // served by an older daemon.
    let mut unknown = session(3, "/srv/old", SessionStatus::Idle);
    unknown.host = HostId("box".into());
    unknown.pool_session = Some("cm-old".into());
    unknown.terminfo = None;
    d.set_sessions(vec![unknown]);
    d.app.table_state.select(Some(0));
    let out = d.render();
    assert!(
        !out.contains("not yours"),
        "absence is not a mismatch: {out}"
    );
}

// =============================================================================
// The preview panel
// =============================================================================

#[test]
fn narrow_layout_hides_preview_when_too_short() {
    // In the vertical stack the preview is dynamic-height and disappears when the
    // viewport can't spare room for both a usable table and a usable preview,
    // even with the preview toggle on.
    let mut d = TestDashboard::new(60, 14);
    // Skip the first-draw auto-hide so we exercise the height guard, not the
    // toggle default.
    d.app.panels_initialized = true;
    d.app.preview_visible = true;
    d.app.detail_visible = true;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let out = d.render();

    assert!(d.app.narrow_layout);
    assert!(
        !out.contains("Terminal Preview"),
        "preview is dropped when the narrow viewport is too short"
    );
    // The compact detail panel still renders above where the preview would be.
    assert!(out.contains("Agent"), "detail stays visible");
}

#[test]
fn preview_auto_refresh_gates() {
    use std::time::{Duration, Instant};
    let mut d = TestDashboard::new(120, 24);
    let interval = Duration::from_secs(10);
    let stale = Instant::now().checked_sub(interval).unwrap();

    // Focused + visible + busy selection + live window + unscrolled + stale
    // fetch → refresh.
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.app.preview_window_id = Some(WindowId::from(100));
    d.app.preview_fetched_at = Some(stale);
    assert!(d.app.wants_preview_auto_refresh(interval));

    // A zero interval disables the timer outright.
    assert!(!d.app.wants_preview_auto_refresh(Duration::ZERO));

    // Each gate independently pauses the refresh.
    d.app.focused = false;
    assert!(!d.app.wants_preview_auto_refresh(interval), "unfocused");
    d.app.focused = true;

    d.app.preview_visible = false;
    assert!(!d.app.wants_preview_auto_refresh(interval), "panel hidden");
    d.app.preview_visible = true;

    d.app.preview_window_id = None;
    assert!(
        !d.app.wants_preview_auto_refresh(interval),
        "no live window"
    );
    d.app.preview_window_id = Some(WindowId::from(100));

    d.app.preview_scroll = 5;
    assert!(!d.app.wants_preview_auto_refresh(interval), "scrolled up");
    d.app.preview_scroll = 0;

    d.app.preview_h_scroll = 8;
    assert!(
        !d.app.wants_preview_auto_refresh(interval),
        "scrolled right"
    );
    d.app.preview_h_scroll = 0;

    // At-rest selection: no new output to fetch, so the timer pauses. Any
    // busy status (`is_busy`) resumes it.
    d.app.sessions[0].status = SessionStatus::Idle;
    assert!(
        !d.app.wants_preview_auto_refresh(interval),
        "selection idle"
    );
    d.app.sessions[0].status = SessionStatus::WaitingForApproval;
    assert!(
        !d.app.wants_preview_auto_refresh(interval),
        "selection at rest"
    );
    // A short-term background task (`BackgroundActive`) is busy — the agent is
    // waiting on it, output is still flowing — so the timer resumes.
    d.app.sessions[0].status = SessionStatus::BackgroundActive;
    assert!(
        d.app.wants_preview_auto_refresh(interval),
        "background task is busy"
    );
    // A parked long-running server (`Idle`) is at-rest — the agent
    // isn't working, so the timer stays paused like any other at-rest row.
    d.app.sessions[0].status = SessionStatus::Idle;
    assert!(
        !d.app.wants_preview_auto_refresh(interval),
        "parked server is at rest, not busy"
    );
    d.app.sessions[0].status = SessionStatus::Active;

    d.app.preview_fetched_at = Some(Instant::now());
    assert!(
        !d.app.wants_preview_auto_refresh(interval),
        "fetch still fresh"
    );
}

#[test]
fn preview_h_scroll_clamps_to_content_width() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    // Lines far wider than the view, so there's real content to clip.
    d.app.preview_text = Some(
        (0..5)
            .map(|i| format!("{i}: {}", "x".repeat(400)))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    d.app.preview_window_id = Some(WindowId::from(100));

    // `scroll_preview_right` saturating-adds unbounded; drive the field far past
    // the clip point, then render.
    d.app.preview_h_scroll = u16::MAX;
    let _ = d.render();

    // The field is clamped to the real clip point (content width minus the
    // preview view width), not left inflated — so scrolling back left moves the
    // view immediately instead of first draining the excess.
    let view_width = d.app.last_preview_rect.unwrap().width as usize;
    let expected = d.app.preview_max_width.saturating_sub(view_width) as u16;
    assert!(expected > 0, "test content must be wider than the view");
    assert_eq!(d.app.preview_h_scroll, expected);
}

#[test]
fn preview_h_scroll_writeback_rearms_auto_refresh() {
    use std::time::{Duration, Instant};
    let mut d = TestDashboard::new(120, 30);
    let interval = Duration::from_secs(10);
    let stale = Instant::now().checked_sub(interval).unwrap();

    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    // Narrow content: nothing to scroll horizontally, so the clip point is 0.
    d.app.preview_text = Some("$ short line\nanother short line".to_string());
    d.app.preview_window_id = Some(WindowId::from(100));
    d.app.preview_fetched_at = Some(stale);

    // An over-scroll right defeats the `preview_h_scroll == 0` auto-refresh
    // gate even though there's nothing past the edge to see...
    d.app.preview_h_scroll = 8;
    assert!(!d.app.wants_preview_auto_refresh(interval));

    // ...but a render clamps the field back to the real clip point (0), so the
    // gate re-arms rather than staying silently stuck off.
    let _ = d.render();
    assert_eq!(d.app.preview_h_scroll, 0);
    assert!(d.app.wants_preview_auto_refresh(interval));
}

#[test]
fn preview_title_shows_age_when_stale() {
    use std::time::{Duration, Instant};
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.app.preview_text = Some("$ hello world".to_string());
    d.app.preview_window_id = Some(WindowId::from(100));

    // No successful fetch recorded (or content cleared): no label.
    d.app.preview_updated_at = None;
    assert_eq!(d.app.preview_age_label(), None);

    // Fresh content: still no label.
    d.app.preview_updated_at = Some(Instant::now());
    assert_eq!(d.app.preview_age_label(), None);
    assert!(
        !d.render().contains("updated"),
        "fresh preview shows no age label"
    );

    // Older than thresholds.preview_stale_secs (default 20) but under a
    // minute: coarse `<1m`, same resolution as the table's Updated column.
    d.app.preview_updated_at = Instant::now().checked_sub(Duration::from_secs(25));
    assert_eq!(
        d.app.preview_age_label().as_deref(),
        Some("updated <1m ago")
    );
    assert!(
        d.render().contains("(updated <1m ago)"),
        "stale preview surfaces its age"
    );

    // Whole minutes once past the first one.
    d.app.preview_updated_at = Instant::now().checked_sub(Duration::from_secs(90));
    assert_eq!(d.app.preview_age_label().as_deref(), Some("updated 1m ago"));
}

#[test]
fn format_coarse_age_has_minute_resolution() {
    assert_eq!(format_coarse_age(0), "<1m");
    assert_eq!(format_coarse_age(59), "<1m");
    assert_eq!(format_coarse_age(60), "1m");
    assert_eq!(format_coarse_age(599), "9m");
    assert_eq!(format_coarse_age(3660), "1h01m");
}

// =============================================================================
// The hosts panel: connection log and ssh options
// =============================================================================

fn host_panel_with_readings(width: u16, height: u16) -> TestDashboard {
    use crate::backend::{Backend, ConnState, RemoteBackend};
    use crate::state::HostId;
    use cm_core::vitals::HostVitals;
    let mut d = TestDashboard::new(width, height);
    d.app.open_host_edit_from(
        ["build", "gpu", "test", "archive"]
            .into_iter()
            .map(|name| super::hosts::HostConfig {
                label: name.into(),
                ssh: Some("test-target".into()),
                disabled: name == "archive",
                icon: (name == "build").then(|| "🚀".into()),
                ..Default::default()
            })
            .collect(),
    );
    for (name, cpu, memory, disk) in [
        ("build", 34.0, 61, 47),
        ("gpu", 86.0, 73, 92),
        ("test", 0.0, 0, 0),
    ] {
        let host = HostId(name.into());
        let remote = RemoteBackend::unconnected_for_tests(host.clone(), Vec::new());
        remote.simulate_link_for_tests(
            if name == "test" {
                ConnState::Failed("SSH connection timed out.\nCheck the target and network.".into())
            } else {
                ConnState::Connected
            },
            true,
        );
        remote.simulate_vitals_for_tests(
            Some(HostVitals {
                cpu_percent: Some(cpu),
                mem_used_bytes: Some(memory),
                mem_total_bytes: Some(100),
                disk_used_bytes: Some(disk),
                disk_available_bytes: Some(100 - disk),
            }),
            Some(std::time::Duration::from_millis(if name == "gpu" {
                38
            } else {
                24
            })),
        );
        d.app.backends.push(Backend::Remote(remote));
    }
    d.set_sessions(
        (1..=5)
            .map(|pid| {
                let mut s = session(pid, "/work/project", SessionStatus::Idle);
                s.host = HostId("build".into());
                s
            })
            .collect(),
    );
    d.app.host_edit.as_mut().unwrap().cursor = 1;
    d
}

#[test]
fn host_list_aligns_sessions_and_live_readings_at_terminal_sizes() {
    for (width, height) in [(160, 45), (120, 40), (100, 28), (80, 24), (60, 22)] {
        let mut d = host_panel_with_readings(width, height);
        let out = d.render();
        let header = out
            .lines()
            .find(|line| line.contains("HOST") && line.contains("STATE"))
            .unwrap();
        let headings: Vec<_> = header[header.find("HOST").unwrap()..]
            .split('│')
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        assert_eq!(
            headings,
            [
                "HOST",
                "STATE",
                if width == 60 { "SES" } else { "SESS" },
                "CPU",
                "MEM",
                "DISK",
                "LATENCY"
            ]
        );
        let build = out
            .lines()
            .find(|line| line.contains("build") && line.contains("34%"))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(build.contains("5"), "{out}");
        let buf = d.terminal.backend().buffer();
        let (name_x, build_y) = find_cell(buf, "build").unwrap();
        assert_eq!(buf[(name_x - 3, build_y)].symbol(), "🚀");
        let (local_x, local_y) = find_cell(buf, "local").unwrap();
        assert_eq!(buf[(local_x - 3, local_y)].symbol(), "🏠");
        let (archive_x, archive_y) = find_cell(buf, "archive").unwrap();
        assert_eq!(
            buf[(archive_x - 3, archive_y)].symbol(),
            d.app.host_icon(&crate::state::HostId("archive".into()))
        );
        // The heading and numeric values end in the same terminal cell.
        for (heading, value) in [
            ("SES", "5"),
            ("CPU", "34%"),
            ("MEM", "61%"),
            ("DISK", "47%"),
            ("LATENCY", "24 ms"),
        ] {
            let label = if heading == "SES" && width != 60 {
                "SESS"
            } else {
                heading
            };
            let header_end = find_cell(buf, label).unwrap().0 + label.len() as u16;
            let aligned_value: String = (header_end - value.len() as u16..header_end)
                .map(|x| buf[(x, build_y)].symbol())
                .collect();
            assert_eq!(
                aligned_value, value,
                "{heading} alignment at {width}: {out}"
            );
        }
        let failure = out
            .lines()
            .find(|line| line.contains("test") && line.contains("failed"))
            .unwrap();
        assert_eq!(
            failure.chars().filter(|c| *c == '—').count(),
            5,
            "offline values must not look like zero"
        );
        assert!(out.lines().any(|line| line.contains("archive")
            && (line.contains("paused") || line.contains("suspended"))));
        for hidden in [
            "test-target",
            "Codex:",
            "attached",
            "first = default",
            "first is default",
        ] {
            assert!(
                !out.contains(hidden),
                "{hidden} must stay out of the compact list: {out}"
            );
        }
        let buf = d.terminal.backend().buffer();
        let (x, y) = find_cell(buf, "92%").unwrap();
        assert_eq!(buf[(x, y)].fg, crate::config::get().colors.ui.error_fg);
        let (x, y) = find_cell(buf, "86%").unwrap();
        assert_eq!(buf[(x, y)].fg, crate::config::get().colors.ui.attention_fg);
    }
}

#[test]
fn host_list_marks_only_connected_servers_with_older_versions() {
    use crate::backend::{Backend, ConnState};
    use ratatui::style::Modifier;
    let current = env!("CARGO_PKG_VERSION");
    for (width, height) in [(120, 40), (80, 24), (60, 22)] {
        let mut d = host_panel_with_readings(width, height);
        let Backend::Remote(remote) = d
            .app
            .backend_for(&crate::state::HostId("build".into()))
            .unwrap()
        else {
            unreachable!()
        };
        let remote = remote.clone();
        for (version, outdated) in [
            (Some("0.0.1"), true),
            (Some(current), false),
            (Some("999.0.0"), false),
            (Some("unknown"), false),
            (None, false),
        ] {
            remote.simulate_server_version_for_tests(version);
            let out = d.render();
            let buf = d.terminal.backend().buffer();
            let (state_x, _) = find_cell(buf, "STATE").unwrap();
            let (_, row_y) = find_cell(buf, "build").unwrap();
            assert_eq!(buf[(state_x - 3, row_y)].symbol() == "↑", outdated, "{out}");
            assert_eq!(out.contains("outdated server"), outdated, "{out}");
            if outdated {
                assert!(buf[(state_x - 3, row_y)].modifier.contains(Modifier::DIM));
            }
        }
        remote.simulate_server_version_for_tests(Some("0.0.1"));
        remote.simulate_link_for_tests(ConnState::Connecting, true);
        assert!(!d.render().contains("↑"));
        remote.simulate_link_for_tests(ConnState::Failed("offline".into()), true);
        assert!(!d.render().contains("↑"));
        remote.simulate_link_for_tests(ConnState::Connected, true);
        d.app.host_edit.as_mut().unwrap().rows[1].disabled = true;
        assert!(!d.render().contains("↑"));
    }
}

#[test]
fn host_list_distinguishes_loading_unavailable_and_partial_readings() {
    use crate::backend::Backend;
    use cm_core::vitals::HostVitals;
    let mut d = host_panel_with_readings(80, 24);
    let Backend::Remote(remote) = d
        .app
        .backend_for(&crate::state::HostId("build".into()))
        .unwrap()
    else {
        unreachable!()
    };
    let remote = remote.clone();
    remote.simulate_vitals_for_tests(None, None);
    let out = d.render();
    let row = out
        .lines()
        .find(|line| line.contains("build") && line.contains("connected"))
        .unwrap();
    assert_eq!(row.matches("n/a").count(), 4);
    remote.simulate_vitals_for_tests(
        Some(HostVitals {
            cpu_percent: Some(f32::NAN),
            mem_used_bytes: Some(50),
            mem_total_bytes: Some(100),
            ..Default::default()
        }),
        Some(std::time::Duration::from_millis(12)),
    );
    let out = d.render();
    let row = out
        .lines()
        .find(|line| line.contains("build") && line.contains("connected"))
        .unwrap();
    assert_eq!(row.matches("n/a").count(), 2);
    assert!(row.contains("50%") && row.contains("12 ms"));
    d.app
        .backend_for(&crate::state::HostId("build".into()))
        .unwrap()
        .invalidate_vitals();
    let out = d.render();
    let row = out
        .lines()
        .find(|line| line.contains("build") && line.contains("connected"))
        .unwrap();
    assert!(
        !row.contains('%') && !row.contains("12 ms"),
        "stale readings must disappear: {out}"
    );
    assert!(d.app.vitals_spinner_phase().is_some());
}

#[test]
fn host_details_help_and_nested_views_keep_modal_ownership() {
    use super::host_edit::HostView;
    let mut d = host_panel_with_readings(80, 24);
    d.press(KeyCode::Enter);
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::Details);
    let out = d.render();
    assert!(
        out.contains("test-target")
            && out
                .lines()
                .any(|line| line.contains("CPU") && line.contains("34%")),
        "{out}"
    );
    assert!(d.app.host_edit.as_ref().unwrap().edit.is_none());
    d.press(KeyCode::Char('?'));
    assert!(d.render().contains("Host commands"));
    let order = d.app.host_edit.as_ref().unwrap().host_order();
    for key in ['d', 'c', 'J', 'a', 'e', 'l', 'f'] {
        d.press(KeyCode::Char(key));
    }
    let panel = d.app.host_edit.as_ref().unwrap();
    assert_eq!(panel.host_order(), order);
    assert!(
        d.app.confirmation.is_none()
            && panel.edit.is_none()
            && panel.log_view.is_none()
            && panel.forward_view.is_none()
    );
    d.press(KeyCode::Esc);
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::Details);
    d.press(KeyCode::Char('l'));
    d.press(KeyCode::Esc);
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::Details);
    d.press(KeyCode::Char('e'));
    d.press(KeyCode::Char('X'));
    d.press(KeyCode::Esc);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[1].label.text(),
        "build"
    );
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::Details);
    d.press(KeyCode::Char('J'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().host_order(),
        order,
        "details must not reorder hidden rows"
    );
    d.press(KeyCode::Esc);
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::List);
    d.app.host_edit.as_mut().unwrap().cursor = 3;
    assert!(!d.render().contains("SSH connection timed out"));
    d.press(KeyCode::Enter);
    let out = d.render();
    assert!(
        out.contains("SSH connection timed out.") && out.contains("Check the target and network."),
        "{out}"
    );
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Esc);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().view,
        HostView::Details,
        "cancel removal returns to details"
    );
    for row in &mut d.app.host_edit.as_mut().unwrap().rows {
        if !row.is_local {
            row.disabled = true;
        }
    }
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('y'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().view,
        HostView::List,
        "removing the inspected row returns to the list"
    );
}

#[test]
fn host_details_reflow_keep_values_readable_and_explain_defaults() {
    use cm_core::agents::codex::{CodexConfig, CodexMode};
    use ratatui::style::Modifier;
    for (width, height) in [(160, 45), (120, 32), (80, 32), (60, 22)] {
        let mut d = host_panel_with_readings(width, height);
        let panel = d.app.host_edit.as_mut().unwrap();
        panel.cursor = 2;
        let row = &mut panel.rows[2];
        row.codex = Some(CodexConfig {
            mode: CodexMode::AppServer,
            ..Default::default()
        });
        row.codex_endpoint.set_text("unix://");
        row.codex_error = None;
        row.clipboard = true;
        row.forwards = crate::ssh_forward::import("3000 4000").unwrap();
        row.forwards[1].disabled = true;
        d.press(KeyCode::Enter);
        let out = d.render();
        let buf = d.terminal.backend().buffer();
        let (cx, cy) = find_cell(buf, "Connection").unwrap();
        assert!(buf[(cx, cy)].modifier.contains(Modifier::BOLD), "{out}");
        let (vx, vy) = find_cell(buf, "92%").unwrap();
        assert_eq!(buf[(vx, vy)].fg, crate::config::get().colors.ui.error_fg);
        assert!(!buf[(vx, vy)].modifier.contains(Modifier::DIM));
        let (mx, my) = find_cell(buf, "73%").unwrap();
        assert!(!buf[(mx, my)].modifier.contains(Modifier::DIM));
        if width >= 120 {
            let (codex_x, codex_y) = find_cell(buf, "Codex").unwrap();
            assert!(
                codex_x > cx && codex_y == cy,
                "wide view puts related sections side by side: {out}"
            );
            assert!(
                out.contains("Default Unix socket") && out.contains("1 enabled / 2 total"),
                "{out}"
            );
        } else if width == 80 {
            let (codex_x, codex_y) = find_cell(buf, "Codex").unwrap();
            assert!(
                codex_x == cx && codex_y > cy,
                "narrow view stacks sections: {out}"
            );
        }
        d.press(KeyCode::End);
        let bottom = d.render();
        assert!(
            bottom.contains("1 enabled / 2 total") && bottom.contains("Default shell"),
            "all services remain reachable: {bottom}"
        );
    }
}

#[test]
fn host_editor_scrolls_long_values_and_keeps_help_visible() {
    use super::HostField;
    let mut d = host_panel_with_readings(60, 14);
    let state = d.app.host_edit.as_mut().unwrap();
    let options = "-o SendEnv=EXAMPLE_ONE -o SendEnv=EXAMPLE_TWO -o SendEnv=EXAMPLE_THREE";
    state.rows[1].options.set_text(options);
    state.begin_edit(HostField::Options);
    let out = d.render();
    assert!(
        out.contains("EXAMPLE_THREE"),
        "the input cursor's line must be visible: {out}"
    );
    assert!(
        out.contains("Quoted SSH arguments"),
        "contextual help must remain pinned: {out}"
    );
    d.press(KeyCode::Home);
    assert!(d.render().contains("Advanced SSH options"));
    d.app
        .host_edit
        .as_mut()
        .unwrap()
        .edit
        .as_mut()
        .unwrap()
        .focus = HostField::ShellCommand;
    let out = d.render();
    assert!(
        out.contains("Work tab command") && out.contains("empty = default shell"),
        "{out}"
    );
    assert!(!out.contains("[3 Services]"));
    d.press(KeyCode::Tab);
    assert!(d.render().contains("Tower integration"));
    d.press(KeyCode::Tab);
    let out = d.render();
    assert!(
        out.contains("Label") && out.contains("Target"),
        "wrapping field focus returns to the start: {out}"
    );
    d.press(KeyCode::Esc);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[1].options.text(),
        options
    );
}

#[test]
fn host_editor_shows_one_form_and_cancels_the_entire_draft() {
    use super::HostField;
    use cm_core::agents::codex::{CodexConfig, CodexMode};
    let mut d = TestDashboard::new(80, 24);
    d.app.open_host_edit_from(Vec::new());
    let panel = d.app.host_edit.as_mut().unwrap();
    let mut row = host_row("build", "");
    row.codex = Some(CodexConfig::default());
    row.codex_endpoint.set_text("unix://");
    panel.rows.push(row);
    panel.cursor = 1;
    d.press(KeyCode::Char('e'));
    let out = d.render();
    for label in [
        "Label",
        "Target",
        "Advanced SSH options",
        "Icon",
        "Codex connection",
        "Clipboard",
        "Work tab command",
    ] {
        assert!(
            out.contains(label),
            "{label} missing from the unified form: {out}"
        );
    }
    assert!(
        !out.contains("[1 Connection]")
            && !out.contains("[2 Codex]")
            && !out.contains("[3 Services]")
    );
    d.press(KeyCode::Char('X'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::CodexMode)
    );
    let out = d.render();
    assert!(
        out.contains("Codex connection") && out.contains("Target") && out.contains("Clipboard"),
        "{out}"
    );
    d.press(KeyCode::Char(' '));
    assert!(d.render().contains("Codex endpoint"));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::Clipboard)
    );
    let out = d.render();
    assert!(
        out.contains("Clipboard") && out.contains("Codex endpoint") && out.contains("Target"),
        "{out}"
    );
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Esc);
    let row = &d.app.host_edit.as_ref().unwrap().rows[1];
    assert_eq!(row.label.text(), "build");
    assert!(!row.clipboard);
    assert_eq!(row.codex.as_ref().unwrap().mode, CodexMode::Native);
}

#[test]
fn host_order_migrates_the_old_default_and_normalizes_saved_labels() {
    use super::hosts::{HostConfig, resolve_order};
    let configs: Vec<_> = ["alpha", "beta", "gamma"]
        .into_iter()
        .map(|label| HostConfig {
            label: label.into(),
            ..Default::default()
        })
        .collect();
    assert_eq!(
        resolve_order(&configs, None, None),
        ["local", "alpha", "beta", "gamma"]
    );
    assert_eq!(
        resolve_order(&configs, None, Some("beta")),
        ["beta", "local", "alpha", "gamma"]
    );
    assert_eq!(
        resolve_order(&configs, None, Some("removed")),
        ["local", "alpha", "beta", "gamma"]
    );
    let saved = ["removed", "gamma", "gamma", "", "local"].map(String::from);
    assert_eq!(
        resolve_order(&configs, Some(&saved), Some("beta")),
        ["gamma", "local", "alpha", "beta"]
    );
    assert_eq!(
        resolve_order(&configs, Some(&[]), Some("beta")),
        ["local", "alpha", "beta", "gamma"]
    );

    let mut old: super::DashboardOverrides = serde_json::from_value(serde_json::json!({
        "default_host": "beta"
    }))
    .unwrap();
    old.prefs.host_order = Some(resolve_order(
        &configs,
        old.prefs.host_order.as_deref(),
        old.default_host.as_deref(),
    ));
    let saved = serde_json::to_value(&old).unwrap();
    assert!(
        saved.get("default_host").is_none(),
        "migration must retire the old default"
    );
    assert_eq!(
        saved["prefs"]["host_order"],
        serde_json::json!(["beta", "local", "alpha", "gamma"])
    );
}

#[test]
fn host_order_follows_reordering_in_the_panel_and_both_pickers() {
    use crate::state::HostId;
    let mut d = dashboard_with_three_hosts(&["/work"], &["/work"], &["/work"]);
    let configs: Vec<_> = ["box", "cloud"]
        .into_iter()
        .map(|label| super::hosts::HostConfig {
            label: label.into(),
            ssh: Some("test-target".into()),
            ..Default::default()
        })
        .collect();
    d.app.open_host_edit_from(configs.clone());
    assert!(!d.render().contains("first is default"));
    assert!(d.render().contains("reorder"));
    // Move localhost below both remotes; the backend at index zero must stay
    // untouched, and no real dial may replace the simulated connections.
    d.press(KeyCode::Char('J'));
    d.press(KeyCode::Char('J'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 2);
    assert!(d.app.host_edit.as_ref().unwrap().rows[2].is_local);
    assert_eq!(
        d.app.extra_prefs.host_order.as_ref().unwrap(),
        &["box", "cloud", "local"]
    );
    assert_eq!(
        d.app
            .backends
            .iter()
            .map(|b| b.host_id().0)
            .collect::<Vec<_>>(),
        ["local", "box", "cloud"]
    );
    assert_eq!(d.app.default_host_or_local(), HostId("box".into()));
    // Localhost retains its protection after moving, and list boundaries and
    // modified keys cannot move it out of the list or reorder the add button.
    for key in ['d', 'c', 'J'] {
        d.press(KeyCode::Char(key));
    }
    d.press_ctrl(KeyCode::Char('K'));
    assert!(d.app.confirmation.is_none());
    assert!(!d.app.host_edit.as_ref().unwrap().rows[2].disabled);
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 2);
    d.press(KeyCode::Down);
    d.press(KeyCode::Char('K'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 3);
    d.press(KeyCode::Up);
    d.press(KeyCode::Char('K'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().host_order(),
        ["box", "local", "cloud"]
    );
    d.press(KeyCode::Up);
    d.press(KeyCode::Char('K'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 0);
    // Uppercase letters belong to the text field while editing.
    d.press(KeyCode::Char('e'));
    d.press(KeyCode::Char('J'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 0);
    d.press(KeyCode::Esc);
    d.press(KeyCode::Esc);
    for key in ['o', 'O'] {
        d.press(KeyCode::Char(key));
        assert!(
            matches!(&d.app.picker.as_ref().unwrap().kind, super::PickerKind::Workdir { host, .. } if host.0 == "box")
        );
        for expected in ["local", "cloud", "box"] {
            d.press_ctrl(KeyCode::Char('h'));
            assert!(
                matches!(&d.app.picker.as_ref().unwrap().kind, super::PickerKind::Workdir { host, .. } if host.0 == expected)
            );
        }
        d.press(KeyCode::Esc);
    }
    assert!(
        matches!(d.press(KeyCode::Char('r')), Some(Action::FetchResumeList { host, .. }) if host.0 == "box")
    );
    d.app.open_resume_picker(HostId("box".into()), Vec::new());
    for expected in ["local", "cloud", "box"] {
        assert!(
            matches!(d.press_ctrl(KeyCode::Char('h')), Some(Action::SwitchResumeHost { host }) if host.0 == expected)
        );
        d.app
            .reseed_resume_picker(HostId(expected.into()), Vec::new());
    }

    // Round-trip through the persisted schema and reopen from connection
    // records in their original order; localhost never becomes such a record.
    let saved = serde_json::to_vec(&super::DashboardOverrides {
        prefs: d.app.extra_prefs.clone(),
        ..Default::default()
    })
    .unwrap();
    let restored: super::DashboardOverrides = serde_json::from_slice(&saved).unwrap();
    let mut reopened = dashboard_with_three_hosts(&[], &[], &[]);
    reopened.app.extra_prefs = restored.prefs;
    reopened.app.open_host_edit_from(configs);
    assert_eq!(
        reopened.app.host_edit.as_ref().unwrap().host_order(),
        ["box", "local", "cloud"]
    );
    assert_eq!(reopened.app.default_host_or_local(), HostId("box".into()));
}

#[test]
fn host_order_keeps_the_selected_row_visible_in_a_long_list() {
    let mut d = TestDashboard::new(120, 20);
    d.app.open_host_edit_from(
        (0..15)
            .map(|i| super::hosts::HostConfig {
                label: format!("h{i}"),
                ssh: Some("test-target".into()),
                ..Default::default()
            })
            .collect(),
    );
    for _ in 0..15 {
        d.press(KeyCode::Char('J'));
    }
    let rendered = d.render();
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("local") && line.contains("connected")),
        "{rendered}"
    );
    assert!(d.app.host_edit.as_ref().unwrap().rows[15].is_local);
    d.press(KeyCode::Down);
    assert!(d.render().contains("+ add host"));
    d.app.host_edit.as_mut().unwrap().message = Some("Codex settings updated".into());
    assert!(d.render().contains("Codex settings updated"));
    for _ in 0..16 {
        d.press(KeyCode::Up);
    }
    assert!(d.render().contains("h0"));
    assert!(d.app.host_edit.as_ref().unwrap().message.is_none());
}

#[test]
fn host_order_survives_rename_and_removing_the_default_promotes_the_next_row() {
    let mut d = TestDashboard::new(120, 30);
    // Suspended remotes exercise persistence without opening real connections.
    let configs: Vec<_> = ["alpha", "beta"]
        .into_iter()
        .map(|label| super::hosts::HostConfig {
            label: label.into(),
            ssh: Some("test-target".into()),
            disabled: true,
            ..Default::default()
        })
        .collect();
    d.app.extra_prefs.host_order = Some(vec!["alpha".into(), "beta".into(), "local".into()]);
    d.app.open_host_edit_from(configs);
    assert!(
        d.app.default_host_or_local().is_local(),
        "a suspended default falls back to this machine"
    );
    d.press(KeyCode::Char('e'));
    d.press_ctrl(KeyCode::Char('u'));
    for c in "renamed".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(
        d.app.extra_prefs.host_order.as_ref().unwrap(),
        &["renamed", "beta", "local"]
    );
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('y'));
    assert_eq!(
        d.app.extra_prefs.host_order.as_ref().unwrap(),
        &["beta", "local"]
    );
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('y'));
    assert_eq!(d.app.extra_prefs.host_order.as_ref().unwrap(), &["local"]);
    assert!(d.app.default_host_or_local().is_local());
}

#[test]
fn the_pooled_tower_host_shows_its_fixed_codex_mode_throughout_edits() {
    use super::HostField;
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit_from(vec![]);
    let panel = d.app.host_edit.as_mut().unwrap();
    panel.rows[0].tower = true;
    panel.rows[0].codex = Some(Default::default());
    panel.rows[0]
        .codex_endpoint
        .set_text("unix://~/legacy.sock");
    d.press(KeyCode::Enter);
    let details = d.render();
    assert!(
        details.contains("app-server (Tower)") && details.contains("Host Tower configuration"),
        "{details}"
    );
    d.press(KeyCode::Char('e'));
    let form = d.render();
    assert!(
        form.contains("app-server (Tower)") && !form.contains("legacy.sock"),
        "{form}"
    );
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::CodexMode)
    );
    d.press(KeyCode::Char(' '));
    assert!(
        d.app.host_edit.as_ref().unwrap().rows[0]
            .codex
            .as_ref()
            .unwrap()
            .mode
            .is_native()
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::ShellCommand)
    );
    assert!(
        d.press(KeyCode::Enter).is_none(),
        "saving other fields must not write Miao's Codex policy"
    );
}

#[test]
fn localhost_is_permanent_and_edits_the_execution_hosts_codex_policy() {
    use cm_core::agents::codex::{CodexConfig, CodexMode};
    let mut d = TestDashboard::new(120, 30);
    let dir = tempfile::tempdir().unwrap();
    d.app.dashboard_state = super::dashboard_state::DashboardState::new(
        dir.path().join("dashboard-overrides.json"),
        env!("CARGO_PKG_VERSION"),
    );
    d.app.open_host_edit();
    let panel = d.app.host_edit.as_mut().unwrap();
    assert!(panel.rows[0].is_local);
    assert_eq!(panel.rows[0].host(), crate::state::HostId::local());
    panel.rows[0].codex = Some(CodexConfig::default());
    panel.rows[0].codex_endpoint.set_text("unix://");
    let count = panel.rows.len();
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('c'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().rows.len(), count);
    assert!(d.app.confirmation.is_none());
    assert!(!d.app.host_edit.as_ref().unwrap().rows[0].disabled);
    let rendered = d.render();
    assert!(rendered.contains("local"));
    assert!(!rendered.contains("connect/disconnect"));
    assert!(!rendered.contains("delete"));

    d.press(KeyCode::Char('e'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::CodexMode)
    );
    let rendered = d.render();
    assert!(rendered.contains("Codex connection [native]"));
    assert!(!rendered.contains("Codex endpoint"));
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::ShellCommand)
    );
    d.press(KeyCode::BackTab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::CodexMode)
    );
    d.press(KeyCode::Char(' '));
    assert!(d.render().contains("Codex endpoint"));
    d.press(KeyCode::Esc);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[0]
            .codex
            .as_ref()
            .unwrap()
            .mode,
        CodexMode::Native
    );
    d.press(KeyCode::Char('e'));
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::CodexEndpoint)
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::ShellCommand)
    );
    for ch in "distrobox enter dev".chars() {
        d.press(KeyCode::Char(ch));
    }
    let Some(Action::ConfigureCodex { host, config }) = d.press(KeyCode::Enter) else {
        panic!("expected host setting action")
    };
    assert_eq!(host, crate::state::HostId::local());
    assert_eq!(config.mode, CodexMode::AppServer);
    d.app.extra_prefs = d.app.dashboard_state.load().unwrap().prefs;
    d.app.open_host_edit_from(vec![]);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[0]
            .shell_command
            .text(),
        "distrobox enter dev"
    );
    assert_eq!(config.endpoint, "unix://");
    assert!(
        !super::hosts::load_hosts()
            .iter()
            .any(|h| h.label == "localhost" || h.label == "local")
    );
}

#[test]
fn remote_host_editor_exposes_codex_only_after_the_host_reports_support() {
    use super::HostField;
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    let panel = d.app.host_edit.as_mut().unwrap();
    let mut row = host_row("test-host", "");
    row.codex = Some(Default::default());
    row.codex_endpoint.set_text("unix://");
    panel.rows.push(row);
    panel.cursor = panel.rows.len() - 1;
    d.press(KeyCode::Char('e'));
    for _ in 0..4 {
        d.press(KeyCode::Tab);
    }
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::CodexMode)
    );
    assert!(!d.render().contains("Codex endpoint"));
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::Clipboard)
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::ShellCommand)
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::Tower)
    );
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::Label)
    );
    for _ in 0..4 {
        d.press(KeyCode::BackTab);
    }
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(HostField::CodexMode)
    );
    d.press(KeyCode::Char(' '));
    let rendered = d.render();
    assert!(
        rendered
            .lines()
            .any(|l| l.contains("Codex connection") && l.contains("[app-server]")),
        "{rendered}"
    );
    assert!(rendered.contains("Codex endpoint"));
    let Some(Action::ConfigureCodex { host, .. }) = d.press(KeyCode::Enter) else {
        panic!("expected host write")
    };
    assert_eq!(host, crate::state::HostId("test-host".into()));
}

#[test]
fn l_opens_the_hosts_panel_connection_log_and_esc_returns() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    // With no configured hosts the cursor sits on "+ add host", where there is
    // no host to log — `l` must not open an empty view over nothing.
    d.press(KeyCode::Char('l'));
    assert!(d.app.host_edit.as_ref().unwrap().log_view.is_none());

    // Give it a row to stand on. (No backend for it, so the log is empty — the
    // view says so rather than showing a blank box.)
    let state = d.app.host_edit.as_mut().unwrap();
    state.rows.push(host_row("skipper", "skipper"));
    state.cursor = 0;
    d.press(KeyCode::Char('l'));
    let view = d.app.host_edit.as_ref().unwrap().log_view.as_ref();
    assert_eq!(view.map(|v| v.host.0.as_str()), Some("skipper"));

    let out = d.render();
    assert!(out.contains("connection log"), "{out}");

    // A stray key inside the log is swallowed, not re-read as a list command —
    // `d` here must never reach the removal confirm.
    d.press(KeyCode::Char('d'));
    assert!(d.app.confirmation.is_none());
    assert!(d.app.host_edit.as_ref().unwrap().log_view.is_some());

    // Esc backs out to the list, not out of the panel.
    d.press(KeyCode::Esc);
    assert!(d.app.host_edit.as_ref().unwrap().log_view.is_none());
    assert_eq!(d.app.input_mode, InputMode::HostEdit);
}

/// A host's ssh options are configured where the host is — the panel's third
/// field — and read back on that host's own row, beside its target.
///
/// The row line is the only place they are ever visible, and a port forward
/// among them has nothing else in the dashboard announcing it: nothing else says
/// a local port is being answered by another machine.
#[test]
fn the_hosts_panel_configures_a_hosts_ssh_options() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    // `a` adds a row on Label; Tab walks Label → Target → Options.
    d.press(KeyCode::Char('a'));
    for c in "box".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Tab);
    for c in "user@box".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::Options)
    );
    for c in "-C -L 8080:localhost:3000".chars() {
        d.press(KeyCode::Char(c));
    }
    let row = &d.app.host_edit.as_ref().unwrap().rows[0];
    assert_eq!(row.target.text(), "user@box");
    assert_eq!(row.options.text(), "-C -L 8080:localhost:3000");

    // Shown as typed: this field has no grammar of its own to canonicalise to.
    let out = d.render();
    assert!(
        out.contains("[ssh] user@box") && out.contains("-C -L 8080:localhost:3000"),
        "{out}"
    );

    // One more Tab reaches Icon, so the cycle still closes.
    d.press(KeyCode::Tab);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::Icon)
    );
}

#[test]
fn port_forward_editor_imports_adds_duplicates_toggles_and_cancels() {
    use super::hosts::HostConfig;
    let mut d = TestDashboard::new(120, 36);
    d.app.open_host_edit_from(vec![HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        disabled: true,
        options: shell_words::split("-L3000:localhost:3000 -D1080 -C").unwrap(),
        ..Default::default()
    }]);
    d.app.host_edit.as_mut().unwrap().cursor = 1;
    let rules = |d: &TestDashboard| d.app.host_edit.as_ref().unwrap().rows[1].forwards.clone();
    assert_eq!(rules(&d).len(), 2);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[1].options.text(),
        "-C"
    );
    d.press(KeyCode::Char('f'));
    assert!(d.render().contains("Port forwards · example"));
    assert!(d.render().contains("Waiting for host"));
    d.press(KeyCode::Char('a'));
    for c in "8080".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(rules(&d).len(), 3, "{}", d.render());
    assert_eq!(rules(&d)[2].forward.tcp().unwrap().destination_port, "8080");
    d.press(KeyCode::Char('y'));
    d.press_ctrl(KeyCode::Char('u'));
    for c in "9090".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert_eq!(rules(&d).len(), 4);
    assert_eq!(rules(&d)[3].forward.tcp().unwrap().destination_port, "8080");
    d.press(KeyCode::Char(' '));
    assert!(rules(&d)[3].disabled);
    assert!(d.render().contains("Off"));
    d.press(KeyCode::Char('a'));
    for c in "invalid".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert!(d.render().contains("Listen port must be between"));
    d.press(KeyCode::Esc);
    assert_eq!(rules(&d).len(), 4);
    d.press(KeyCode::Char('i'));
    d.app.paste_port_forward("5173\n6006");
    assert_eq!(
        rules(&d).len(),
        4,
        "pasting never implicitly applies a rule"
    );
    d.press(KeyCode::Enter);
    assert_eq!(rules(&d).len(), 6);
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('n'));
    assert_eq!(rules(&d).len(), 6);
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('y'));
    assert_eq!(rules(&d).len(), 5);
    d.press(KeyCode::Esc);
    assert!(d.app.host_edit.as_ref().unwrap().forward_view.is_none());
}

#[test]
fn forwarding_configuration_does_not_replace_a_hosts_connection() {
    use super::hosts::HostConfig;
    let host = HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        ..Default::default()
    };
    let old = App::dialled_identities(std::slice::from_ref(&host), &Default::default());
    let changed = HostConfig {
        forwards: crate::ssh_forward::import("3000 8080").unwrap(),
        ..host
    };
    let new = App::dialled_identities(&[changed], &Default::default());
    assert_eq!(App::plan_reconcile(&old, &new), vec![Some(0)]);
}

#[test]
fn work_tab_command_edits_apply_without_replacing_the_connection() {
    use super::hosts::HostConfig;
    let host = HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        ..Default::default()
    };
    let old = App::dialled_identities(std::slice::from_ref(&host), &Default::default());
    let changed = HostConfig {
        shell_command: Some("zellij".into()),
        ..host
    };
    let new = App::dialled_identities(&[changed], &Default::default());
    assert_eq!(App::plan_reconcile(&old, &new), vec![Some(0)]);
}

#[test]
fn tower_host_editor_round_trips_remote_opt_in() {
    use super::{HostField, hosts::HostConfig};
    let mut d = TestDashboard::new(120, 36);
    let legacy = serde_json::json!({"label": "example", "ssh": "example", "disabled": true});
    d.app
        .open_host_edit_from(vec![serde_json::from_value(legacy).unwrap()]);
    let panel = d.app.host_edit.as_mut().unwrap();
    panel.cursor = 1;
    assert!(!panel.rows[1].tower);
    panel.begin_edit(HostField::Tower);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Esc);
    let panel = d.app.host_edit.as_mut().unwrap();
    assert!(!panel.rows[1].tower);
    panel.begin_edit(HostField::Tower);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Enter);
    let host = d.app.host_edit.as_ref().unwrap().rows[1].config().unwrap();
    let saved: HostConfig = serde_json::from_value(serde_json::to_value(host).unwrap()).unwrap();
    assert!(saved.tower);
    d.app.open_host_edit_from(vec![saved]);
    assert!(d.app.host_edit.as_ref().unwrap().rows[1].tower);
}

#[test]
fn work_tab_command_editor_saves_cancels_and_clears_the_optional_setting() {
    use super::HostField;
    use super::hosts::HostConfig;
    use crate::state::HostId;

    let mut d = TestDashboard::new(120, 36);
    d.app.open_host_edit_from(vec![HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        disabled: true,
        shell_command: Some("tmux".into()),
        ..Default::default()
    }]);
    let panel = d.app.host_edit.as_mut().unwrap();
    panel.cursor = 1;
    panel.begin_edit(HostField::ShellCommand);
    assert!(d.render().contains("Work tab command"));
    assert!(d.render().contains("tmux"));
    d.press_ctrl(KeyCode::Char('u'));
    for ch in "zellij".chars() {
        d.press(KeyCode::Char(ch));
    }
    d.press(KeyCode::Esc);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[1]
            .shell_command
            .text(),
        "tmux"
    );

    d.app
        .host_edit
        .as_mut()
        .unwrap()
        .begin_edit(HostField::ShellCommand);
    d.press_ctrl(KeyCode::Char('u'));
    for ch in "zellij".chars() {
        d.press(KeyCode::Char(ch));
    }
    d.press(KeyCode::Enter);
    let command = d.app.host_edit.as_ref().unwrap().rows[1]
        .config()
        .unwrap()
        .shell_command;
    assert_eq!(command.as_deref(), Some("zellij"));
    assert_eq!(
        d.app
            .host_shell_commands
            .get(&HostId("example".into()))
            .map(String::as_str),
        Some("zellij")
    );

    d.app
        .host_edit
        .as_mut()
        .unwrap()
        .begin_edit(HostField::ShellCommand);
    d.press_ctrl(KeyCode::Char('u'));
    d.press(KeyCode::Char(' '));
    assert!(d.render().contains("(default shell)"));
    d.press(KeyCode::Enter);
    assert!(
        d.app.host_edit.as_ref().unwrap().rows[1]
            .config()
            .unwrap()
            .shell_command
            .is_none()
    );
    assert!(
        !d.app
            .host_shell_commands
            .contains_key(&HostId("example".into()))
    );
}

#[test]
fn forwarding_manager_respects_modal_ownership_and_saved_host_edits() {
    use super::hosts::HostConfig;
    let mut d = TestDashboard::new(120, 36);
    d.app.open_host_edit_from(vec![HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        disabled: true,
        ..Default::default()
    }]);
    assert!(
        !d.app.selected_host_has_forwards(),
        "localhost has no SSH forwarding control"
    );
    d.app.host_edit.as_mut().unwrap().cursor = 1;
    d.press(KeyCode::Char('e'));
    d.press(KeyCode::Char('x'));
    d.app.open_port_forwards();
    assert!(d.render().contains("Save the host changes"));
    assert!(d.app.host_edit.as_ref().unwrap().forward_view.is_none());
    d.press(KeyCode::Esc);
    d.press(KeyCode::Char('e'));
    d.app.open_port_forwards();
    d.press(KeyCode::Char('a'));
    for c in "3000".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    d.press(KeyCode::Esc); // Back to host form.
    d.press(KeyCode::Esc); // Cancel host form, keeping independently saved ports.
    assert_eq!(d.app.host_edit.as_ref().unwrap().rows[1].forwards.len(), 1);
    d.press(KeyCode::Char('d'));
    d.press(KeyCode::Char('f')); // A removal prompt owns the key, not the list shortcut.
    assert!(d.app.host_edit.as_ref().unwrap().forward_view.is_none());
}

#[test]
fn forwarding_list_scrolls_and_socket_hosts_hide_ssh_controls() {
    use super::hosts::HostConfig;
    let mut d = TestDashboard::new(90, 24);
    let ports = (3000..3016)
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    d.app.open_host_edit_from(vec![HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        disabled: true,
        forwards: crate::ssh_forward::import(&ports).unwrap(),
        ..Default::default()
    }]);
    d.app.host_edit.as_mut().unwrap().cursor = 1;
    d.press(KeyCode::Char('f'));
    for _ in 0..14 {
        d.press(KeyCode::Down);
    }
    d.press_ctrl(KeyCode::Char('n'));
    d.press_ctrl(KeyCode::Char('n')); // Stay on the last forward.
    assert!(d.render().contains("3015"));
    d.press(KeyCode::Enter);
    assert!(
        d.render()
            .lines()
            .any(|line| line.contains("Local port") && line.contains("3015"))
    );
    d.press(KeyCode::Esc);
    for _ in 0..16 {
        d.press_ctrl(KeyCode::Char('p'));
    }
    d.press(KeyCode::Enter);
    assert!(
        d.render()
            .lines()
            .any(|line| line.contains("Local port") && line.contains("3000"))
    );
    d.press(KeyCode::Esc);
    d.press(KeyCode::Esc);
    d.app.host_edit.as_mut().unwrap().rows[1].is_socket = true;
    assert!(!d.app.selected_host_has_forwards());
    d.press(KeyCode::Char('e'));
    let rendered = d.render();
    assert!(!rendered.contains("Advanced SSH options"));
    assert!(!rendered.contains("Port forwards"));
    assert!(!rendered.contains("Work tab command"));
}

/// Configuration stays out of the compact list and is available on demand.
#[test]
fn clipboard_policy_is_shown_in_host_details() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit_from(Vec::new());
    let state = d.app.host_edit.as_mut().unwrap();
    state.rows.push(host_row("box", "test-target"));
    state.cursor = 1;
    assert!(!d.render().contains("test-target"));
    d.press(KeyCode::Enter);
    let out = d.render();
    assert!(out.contains("test-target"), "{out}");
    assert!(
        out.lines()
            .any(|line| line.contains("Clipboard") && line.contains("Off")),
        "{out}"
    );
    d.app.host_edit.as_mut().unwrap().rows[1].clipboard = true;
    assert!(
        d.render()
            .lines()
            .any(|line| line.contains("Clipboard") && line.contains("On"))
    );
}

/// The clipboard is a **field**, not a panel key: it shows its own state in the
/// Services section, `Space` flips it, and `Esc` puts it back like any other field.
///
/// The old `p` in the list was invisible until you read the footer and had no way
/// to say what it currently was. Being a field, `[off]` is on screen the moment
/// the editor opens — and it inherits the row snapshot, so abandoning an edit
/// abandons this too.
#[test]
fn the_clipboard_is_a_field_in_the_row_editor() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    // No target, so committing the row exercises the commit without standing up a
    // backend — the same trick `esc_abandons_a_hosts_row_edit_and_enter_keeps_it`
    // uses, and here it also keeps an ssh host out of the shared `hosts.json`.
    let state = d.app.host_edit.as_mut().unwrap();
    state.rows.push(host_row("box", ""));
    state.cursor = 0;
    let row = |d: &TestDashboard| d.app.host_edit.as_ref().unwrap().rows[0].clipboard;

    // The list has no key for it any more — `p` there must be inert.
    d.press(KeyCode::Char('p'));
    assert!(!row(&d), "`p` in the list must no longer toggle anything");

    // Clipboard policy is visible immediately; Tab reaches it even when
    // this host has no Codex settings to show.
    d.press(KeyCode::Char('e'));
    assert!(d.render().contains("Clipboard"));
    for _ in 0..4 {
        d.press(KeyCode::Tab);
    }
    let out = d.render();
    assert!(out.contains("Clipboard"), "{out}");
    assert!(out.contains("[off]"), "{out}");
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::Clipboard)
    );
    d.press(KeyCode::Char(' '));
    assert!(row(&d), "Space must toggle it on");
    let out = d.render();
    assert!(out.contains("[on]"), "{out}");
    assert!(
        out.contains("Space toggle"),
        "the hint names the key: {out}"
    );
    // The arrows have no cursor to move here, so they flip it too.
    d.press(KeyCode::Left);
    assert!(!row(&d), "← must toggle it back");
    d.press(KeyCode::Right);
    assert!(row(&d));

    // `Enter` commits rather than toggling — a key that means "save" on the other
    // four fields must not mean "change" on this one.
    d.press(KeyCode::Enter);
    assert!(row(&d), "Enter must not have flipped it");
    assert!(d.app.host_edit.as_ref().unwrap().edit.is_none());

    // And `Esc` abandons it with the rest of the row.
    d.press(KeyCode::Char('e'));
    for _ in 0..4 {
        d.press(KeyCode::Tab);
    }
    d.press(KeyCode::Char(' '));
    assert!(!row(&d));
    d.press(KeyCode::Esc);
    assert!(row(&d), "Esc must restore the pre-edit value");
}

// =============================================================================
// The hosts row editor
// =============================================================================

/// The row editor is a **card over the list**, not a form pinned under it.
///
/// The form used to take eight of the popup's rows the moment you pressed `e`,
/// and this panel has no scrolling — so on a full list the hosts at the bottom
/// simply left the screen while you were editing one of them. As a card it costs
/// the list nothing, it insets inside the panel's frame so it reads as floating
/// over it, it dims what stopped listening, and it can say which of the two
/// things `Esc` will do.
#[test]
fn the_hosts_row_editor_draws_as_a_card_over_the_list() {
    use ratatui::style::Modifier;
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    let state = d.app.host_edit.as_mut().unwrap();
    // Seven compact host rows remain available behind the modal editor.
    for i in 1..=7 {
        state.rows.push(host_row(&format!("h{i}"), ""));
    }
    state.cursor = 0;
    let out = d.render();
    assert!(out.contains("h7"), "the list starts full: {out}");

    d.press(KeyCode::Char('e'));
    let out = d.render();
    assert!(out.contains("Edit Host"), "the card names itself: {out}");
    assert!(
        out.contains("h1"),
        "the list remains behind the taller card: {out}"
    );
    let card = out
        .lines()
        .find(|l| l.contains("Edit Host"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        card.trim_start().starts_with('\u{2502}'),
        "the panel's own border survives beside the card: {card}"
    );

    // The list goes dim under it: every key belongs to the form while it is up,
    // including the `j`/`k`/`d` that move and delete rows out there.
    let buf = d.terminal.backend().buffer();
    let dim_at = |needle: &str| {
        let (x, y) = find_cell(buf, needle).unwrap_or_else(|| panic!("{needle} not drawn"));
        buf[(x, y)].style().add_modifier.contains(Modifier::DIM)
    };
    assert!(dim_at("HOST"), "the list must read as no longer listening");
    assert!(!dim_at("Edit Host"), "the card itself must not");

    // The line the card holds for a per-field hint is held whether the focused
    // field has one or not — otherwise `Tab` shunts the fields up and down under
    // the cursor as it walks past the ones that do.
    let row_of = |out: &str, needle: &str| out.lines().position(|l| l.contains(needle));
    let quiet = d.render();
    assert!(
        !quiet.contains("Space toggle"),
        "Label has no hint: {quiet}"
    );
    for _ in 0..4 {
        d.press(KeyCode::Tab);
    }
    let hinted = d.render();
    assert!(hinted.contains("Space toggle"), "{hinted}");
    assert!(
        quiet.contains("Clipboard"),
        "all sections share the same form"
    );
    d.press(KeyCode::Tab);
    let quiet_service = d.render();
    assert_eq!(
        row_of(&quiet_service, "Clipboard"),
        row_of(&hinted, "Clipboard"),
        "a field hint must not move fields in the form"
    );

    // A row the edit *created* says so, because there `Esc` drops it rather than
    // putting it back — the inline form had nowhere to tell you that.
    d.press(KeyCode::Esc);
    assert!(
        d.render().contains("h7"),
        "closing the card restores the full list"
    );
    d.press(KeyCode::Char('a'));
    let out = d.render();
    assert!(out.contains("Add Host"), "{out}");
}

/// A value too long for the card **wraps**; the card grows to hold it.
///
/// Several `-L` forwards can outrun even the wider card's width.
/// Truncating at the frame was worse here than in the panel's own read-only
/// rows: the hidden tail was still in the field, saved on `Enter` and editable by
/// a cursor nothing on screen could place — so the fix is more lines, not an `…`.
#[test]
fn the_hosts_editor_wraps_a_value_too_long_for_its_card() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    let opts = "-L 8010:localhost:8010 -L 8020:localhost:8020 -L 8089:localhost:8089 -L 8088:localhost:8088 -L 7891:localhost:7891";
    let state = d.app.host_edit.as_mut().unwrap();
    state.rows.push(super::HostRow {
        options: super::picker::TextInput::with_text(opts),
        ..host_row("skipper", "skipper")
    });
    state.cursor = 0;
    d.press(KeyCode::Char('e'));

    let out = d.render();
    let lines: Vec<&str> = out.lines().collect();
    let row_of = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle} not drawn: {out}"))
    };
    let opts_row = row_of("Advanced SSH options");
    let icon_row = row_of("Icon");
    let tail = lines[opts_row + 1..icon_row]
        .iter()
        .find(|line| line.contains("7891:localhost:7891"))
        .expect("forward tail must wrap above the next field");
    assert!(tail.find("7891:localhost:7891").unwrap() >= lines[opts_row].find("-L 8010").unwrap());
    assert!(
        icon_row > opts_row + 1,
        "the field grows to show the full value"
    );
    assert!(
        out.contains("Icon"),
        "the next field follows the wrapped value: {out}"
    );
    assert!(
        out.contains("Clipboard"),
        "later settings stay visible in the same form: {out}"
    );
}

/// Wrapping a field under a cursor is not the same problem as wrapping a log
/// line: the offsets have to survive it.
#[test]
fn wrapping_a_field_value_tiles_the_text_exactly() {
    use super::draw::wrap_ranges;
    use unicode_width::UnicodeWidthStr;

    let text = "-L 8010:localhost:8010 -L 8089:localhost:8089";
    let seg = |r: &std::ops::Range<usize>| text[r.start..r.end].to_string();
    let ranges = wrap_ranges(text, 25);
    // Nothing dropped and nothing collapsed — the cursor's byte offset has to
    // keep pointing at the character it did.
    assert_eq!(ranges.iter().map(seg).collect::<String>(), text);
    assert!(ranges.iter().all(|r| seg(r).width() <= 25), "{ranges:?}");
    // Broken past a space rather than mid-argument.
    assert_eq!(seg(&ranges[0]), "-L 8010:localhost:8010 ");

    // A token with no break in it is hard-broken rather than left to run off the
    // card — an ssh option can be one long word.
    let long = "8010:localhost:8010";
    assert_eq!(
        wrap_ranges(long, 8)
            .iter()
            .map(|r| &long[r.start..r.end])
            .collect::<Vec<_>>(),
        vec!["8010:loc", "alhost:8", "010"]
    );

    // A run of spaces is text the user typed and can delete, not layout.
    let spaced = "a  b";
    assert_eq!(wrap_ranges(spaced, 10).len(), 1);
    assert_eq!(
        wrap_ranges(spaced, 10)
            .iter()
            .map(|r| &spaced[r.start..r.end])
            .collect::<String>(),
        spaced
    );

    // An empty field still gets a line, so it still gets a row — and a cursor.
    assert_eq!(wrap_ranges("", 10), vec![0..0]);
}

/// The row editor's fields walk by every idiom the dashboard binds
/// elsewhere, and — the point — they walk **backwards** too. `Tab`-only meant
/// overshooting Options cost three more presses.
#[test]
fn the_hosts_panel_walks_its_fields_in_both_directions() {
    use super::HostField::*;
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    let focus = |d: &TestDashboard| d.app.host_edit.as_ref().unwrap().focus();

    d.press(KeyCode::Char('a'));
    assert_eq!(focus(&d), Some(Label));
    d.press(KeyCode::Tab);
    assert_eq!(focus(&d), Some(Target));
    d.press(KeyCode::Down);
    assert_eq!(focus(&d), Some(Options));
    d.press_ctrl(KeyCode::Char('n'));
    assert_eq!(focus(&d), Some(Icon));
    d.press(KeyCode::Tab);
    assert_eq!(focus(&d), Some(Clipboard));
    d.press(KeyCode::Tab);
    assert_eq!(focus(&d), Some(ShellCommand));
    d.press(KeyCode::Tab);
    assert_eq!(focus(&d), Some(Tower));
    // The form is a ring, so the last field steps to the first.
    d.press(KeyCode::Tab);
    assert_eq!(focus(&d), Some(Label));

    d.press(KeyCode::BackTab);
    assert_eq!(focus(&d), Some(Tower));
    d.press(KeyCode::BackTab);
    assert_eq!(focus(&d), Some(ShellCommand));
    d.press(KeyCode::BackTab);
    assert_eq!(focus(&d), Some(Clipboard));
    d.press(KeyCode::Up);
    assert_eq!(focus(&d), Some(Icon));
    d.press_ctrl(KeyCode::Char('p'));
    assert_eq!(focus(&d), Some(Options));

    // None of it typed anything: the field keys are intercepted ahead of the
    // text input, which would otherwise have eaten `n` and `p`.
    assert_eq!(d.app.host_edit.as_ref().unwrap().rows[0].label.text(), "");
}

/// `Esc` abandons a row edit where `Enter` keeps it. The two used to be the same
/// key, so there was no way to back out of a mistyped target — and the footer
/// said "back", which is what `Esc` means everywhere else in the app.
#[test]
fn esc_abandons_a_hosts_row_edit_and_enter_keeps_it() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    let rows = |d: &TestDashboard| {
        d.app
            .host_edit
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.label.text().to_string())
            .collect::<Vec<_>>()
    };

    // A row with no target never reaches `hosts.json` (nothing to dial), so
    // committing it here exercises the commit without standing up a backend.
    d.press(KeyCode::Char('a'));
    for c in "box".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Enter);
    assert!(d.app.host_edit.as_ref().unwrap().edit.is_none());
    assert_eq!(rows(&d), ["box"]);

    // Editing it and pressing Esc puts back what was there before the edit…
    d.press(KeyCode::Char('e'));
    for c in "-typo".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(rows(&d), ["box-typo"]);
    d.press(KeyCode::Esc);
    assert_eq!(rows(&d), ["box"]);
    // …and leaves the panel open: it cancelled the row, not the view.
    assert!(d.app.host_edit.as_ref().unwrap().edit.is_none());
    assert_eq!(d.app.input_mode, InputMode::HostEdit);

    // A row the edit *created* has nothing to restore, so cancelling removes it
    // again — an empty row was never a host on disk, and leaving it in the list
    // would be a lie about what is configured.
    d.press(KeyCode::Char('a'));
    for c in "half".chars() {
        d.press(KeyCode::Char(c));
    }
    assert_eq!(rows(&d), ["box", "half"]);
    d.press(KeyCode::Esc);
    assert_eq!(rows(&d), ["box"]);
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 1, "on '+ add'");

    // Esc from the list still closes the panel — the cancel is scoped to an
    // edit in progress, and there is none now.
    d.press(KeyCode::Esc);
    assert!(d.app.host_edit.is_none());
}

/// The fields are `TextInput`s, so a typo in the middle of a target is fixable
/// in place. They used to be push/pop `String`s: the only edit was at the end,
/// and the cursor drawn after the text was decorative.
#[test]
fn a_hosts_panel_field_edits_at_the_cursor() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    d.press(KeyCode::Char('a'));
    for c in "usr@box".chars() {
        d.press(KeyCode::Char(c));
    }
    // Back over "r@box" and repair the front of the string.
    for _ in 0..5 {
        d.press(KeyCode::Left);
    }
    d.press(KeyCode::Char('e'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[0].label.text(),
        "user@box"
    );
    // Readline keys ride along with the arrows, and they are cursor-relative
    // too: ^u kills to the start *from where the cursor is*, not the whole line.
    d.press_ctrl(KeyCode::Char('u'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[0].label.text(),
        "r@box"
    );
}

/// From the list, `^e`/`^t` open the editor *on* the field they name — `e`
/// always lands on Label, which put the emoji picker five keys away from a row
/// whose icon you wanted to change.
#[test]
fn ctrl_keys_open_the_hosts_editor_on_a_named_field() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    let state = d.app.host_edit.as_mut().unwrap();
    state.rows.push(host_row("box", "user@box"));
    state.cursor = 0;

    d.press_ctrl(KeyCode::Char('t'));
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().focus(),
        Some(super::HostField::Target)
    );
    d.press(KeyCode::Esc);

    // `^e` goes one step further and opens the picker, since picking is what
    // the icon field is for. The panel stays alive underneath to receive it.
    d.press_ctrl(KeyCode::Char('e'));
    assert_eq!(d.app.input_mode, InputMode::Picker);
    assert!(matches!(
        d.app.picker.as_ref().unwrap().kind,
        super::PickerKind::HostEmoji
    ));
    d.app.apply_host_emoji_pick("\u{1F680}");
    assert_eq!(d.app.input_mode, InputMode::HostEdit);
    let state = d.app.host_edit.as_ref().unwrap();
    assert_eq!(state.focus(), Some(super::HostField::Icon));
    assert_eq!(state.rows[0].icon.text(), "\u{1F680}");

    // And it is an *edit*, so Esc undoes the pick like any other field change.
    d.press(KeyCode::Esc);
    let state = d.app.host_edit.as_ref().unwrap();
    assert_eq!(state.rows[0].icon.text(), "");
    assert!(state.edit.is_none());

    // Inside a *text* field the same key keeps its readline meaning: the picker
    // belongs to the Icon field, not to the form.
    d.press(KeyCode::Char('e'));
    d.press(KeyCode::Left);
    d.press_ctrl(KeyCode::Char('e'));
    d.press(KeyCode::Char('y'));
    assert_eq!(d.app.input_mode, InputMode::HostEdit);
    assert_eq!(
        d.app.host_edit.as_ref().unwrap().rows[0].label.text(),
        "boxy"
    );
}

/// A Ctrl-modified key never falls through to the list's plain-letter commands.
/// `^d` reaching `d` would put a removal confirm on screen for a keystroke the
/// user meant as "page down" or as nothing at all.
#[test]
fn a_ctrl_key_does_not_trigger_the_hosts_lists_plain_commands() {
    let mut d = TestDashboard::new(120, 30);
    d.app.open_host_edit();
    // This fixture exercises remote rows; localhost is covered separately.
    d.app.host_edit.as_mut().unwrap().rows.clear();
    let state = d.app.host_edit.as_mut().unwrap();
    state.rows.push(host_row("box", "user@box"));
    state.cursor = 0;

    d.press_ctrl(KeyCode::Char('d'));
    assert!(d.app.confirmation.is_none());
    d.press_ctrl(KeyCode::Char('a'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().rows.len(), 1);
    d.press_ctrl(KeyCode::Char('l'));
    assert!(d.app.host_edit.as_ref().unwrap().log_view.is_none());

    // ^n/^p are the list's ↑↓ under the pickers' names, and are the exception.
    d.press_ctrl(KeyCode::Char('n'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 1, "on '+ add'");
    d.press_ctrl(KeyCode::Char('p'));
    assert_eq!(d.app.host_edit.as_ref().unwrap().cursor, 0);
}

// =============================================================================
// Host status, tallies, and the dialing cloud
// =============================================================================

#[test]
fn a_host_status_is_flattened_and_truncated_to_its_row() {
    use super::draw::one_line;
    // The case this exists for: a host quoting a multi-line refusal. A `\n`
    // inside a Span corrupts the row rather than wrapping, so it must not
    // survive; the `…` is what says the rest is elsewhere (`l`).
    let refusal = "could not deploy miao-server: Could not start dynamically linked executable:\n/home/u/.cache/captain-miao/bin/miao-server\nNixOS cannot run dynamically linked executables";
    let out = one_line(refusal, 40);
    assert!(!out.contains('\n'), "{out}");
    assert_eq!(out.chars().count(), 40, "{out}");
    assert!(out.ends_with('…'), "{out}");
    // Short text is left alone, newlines and all.
    assert_eq!(one_line("connected", 40), "connected");
    assert_eq!(one_line("a\nb", 40), "a b");
}

#[test]
fn the_host_tally_prints_only_the_non_empty_buckets() {
    let ui = crate::config::UiColors::default();
    let text = |good, error, down| {
        super::draw::host_tally_spans(
            &super::HostTally {
                good,
                error,
                down,
                connecting: 0,
            },
            &ui,
            true,
        )
        .iter()
        .map(|s| s.content.to_string())
        .collect::<String>()
    };
    // The cloud carries its emoji variation selector: the bare U+2601 is a
    // hairline text glyph that vanished against the header.
    // All healthy: one green number, nothing else — the quiet case stays quiet.
    // No separator before the first count: `unicode-width` measures the VS16
    // sequence as 2 cells and ratatui reserves both, so a terminal that paints
    // the glyph 1 cell wide leaves the second blank — an explicit space on top
    // of that read as a two-cell gulf between the cloud and its number.
    assert_eq!(text(3, 0, 0), "\u{2601}\u{fe0f}3");
    // A problem announces itself by a number appearing, not by a 0 changing.
    // The numbers still separate from *each other* — nothing else tells them
    // apart at this width.
    assert_eq!(text(2, 1, 0), "\u{2601}\u{fe0f}2 1");
    assert_eq!(text(0, 0, 2), "\u{2601}\u{fe0f}2");
    assert_eq!(text(1, 2, 3), "\u{2601}\u{fe0f}1 2 3");
}

/// A host that is still dialing is the one bucket with no number of its own: it
/// blinks the cloud, and forces the *connected* count on screen at zero so the
/// header can't be read as "one host, up" while the handshake is still running.
#[test]
fn a_dialing_host_blinks_the_cloud_and_holds_the_count_at_zero() {
    use super::draw::{connect_blink_lit, host_tally_spans};
    let ui = crate::config::UiColors::default();
    let text = |tally: &super::HostTally, lit| {
        host_tally_spans(tally, &ui, lit)
            .iter()
            .map(|s| s.content.to_string())
            .collect::<String>()
    };
    let dialing = super::HostTally {
        connecting: 1,
        ..Default::default()
    };
    assert_eq!(text(&dialing, true), "\u{2601}\u{fe0f}0");
    // The dark half swaps the cloud for exactly the width `unicode-width`
    // measures it as, so the right-aligned header cluster holds still.
    assert_eq!(text(&dialing, false), "  0");
    // The count is the truth as it stands, not a placeholder: a second host
    // already up shows as 1 while the first one dials.
    let mixed = super::HostTally {
        good: 1,
        connecting: 1,
        ..Default::default()
    };
    assert_eq!(text(&mixed, true), "\u{2601}\u{fe0f}1");
    // A dropped link still gets its own dim number — dialing is not "down".
    let dropped = super::HostTally {
        down: 1,
        connecting: 1,
        ..Default::default()
    };
    assert_eq!(text(&dropped, true), "\u{2601}\u{fe0f}0 1");
    // Settled hosts never blink: nothing dialing, so the phase is never dark.
    assert_eq!(
        text(
            &super::HostTally {
                good: 2,
                ..Default::default()
            },
            true
        ),
        "\u{2601}\u{fe0f}2"
    );

    // Lit for most of the cycle, and it does come back around — a "wait a
    // moment" hint, not a strobe.
    use std::time::Duration;
    assert!(connect_blink_lit(Duration::ZERO));
    assert!(connect_blink_lit(Duration::from_millis(899)));
    assert!(!connect_blink_lit(Duration::from_millis(900)));
    assert!(!connect_blink_lit(Duration::from_millis(1399)));
    assert!(connect_blink_lit(Duration::from_millis(1400)));
    // Nothing accumulates across the wrap: the same phase a period later.
    assert!(!connect_blink_lit(Duration::from_millis(900 + 1400)));
}

/// The hosts panel's utilisation spinner: one frame per step, wrapping, and off
/// the wall clock so nothing has to hold an animation cursor. Same shape as the
/// blink above, and pinned for the same reason — the run loop redraws on the
/// *change* of this number, so a phase that stuck or jumped would show up as a
/// frozen or stuttering spinner rather than as a failure anywhere.
#[test]
fn the_vitals_spinner_advances_one_frame_a_step_and_wraps() {
    use super::draw::{VITALS_SPINNER, VITALS_SPINNER_STEP, vitals_spinner_frame};
    use std::time::Duration;
    let step = VITALS_SPINNER_STEP;
    assert_eq!(vitals_spinner_frame(Duration::ZERO), 0);
    // Held for the whole step, then exactly one frame on.
    assert_eq!(vitals_spinner_frame(step - Duration::from_millis(1)), 0);
    assert_eq!(vitals_spinner_frame(step), 1);
    assert_eq!(vitals_spinner_frame(step * 2), 2);
    // And around: the clock never accumulates into an out-of-range index.
    let cycle = step * VITALS_SPINNER.len() as u32;
    assert_eq!(vitals_spinner_frame(cycle), 0);
    assert_eq!(vitals_spinner_frame(cycle * 1000 + step * 3), 3);
}

/// The table's trailing line while a host is still dialing. Its whole job is to
/// distinguish "no sessions there" from "not asked yet", so it names the host
/// when there is one to name and counts them when there isn't.
#[test]
fn the_loading_line_names_one_host_and_counts_several() {
    use super::draw::connecting_row_label;
    use crate::state::HostId;
    let host = |s: &str| HostId(s.into());
    assert_eq!(connecting_row_label(&[]), None);
    assert_eq!(
        connecting_row_label(&[host("box")]).as_deref(),
        Some("loading sessions from box…")
    );
    assert_eq!(
        connecting_row_label(&[host("box"), host("buildbox")]).as_deref(),
        Some("loading sessions from 2 remote hosts…")
    );
}

/// One host's connection says nothing about another's rows. A box that has
/// answered shows its sessions immediately, while the trailing line names only
/// the box still being waited on — the whole point of mirroring per host.
#[test]
fn a_connected_host_shows_its_sessions_while_another_still_loads() {
    use crate::backend::{Backend, ConnState, RemoteBackend};
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 12);
    let quick = HostId("quick".into());
    let slow = HostId("slow".into());
    let mut there = session(1, "/srv/there", SessionStatus::Idle);
    there.host = quick.clone();
    d.set_sessions(vec![there.clone()]);
    d.app
        .backends
        .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
            quick.clone(),
            vec![there],
        )));
    let dialing = RemoteBackend::unconnected_for_tests(slow.clone(), Vec::new());
    dialing.simulate_link_for_tests(ConnState::Connecting, false);
    d.app.backends.push(Backend::Remote(dialing));

    assert_eq!(d.app.connecting_hosts(), vec![slow]);
    let out = d.render();
    // The answered host's row is on screen…
    assert!(out.contains("session-1"), "{out}");
    // …under a line naming only the host still to answer.
    assert!(out.contains("loading sessions from slow…"), "{out}");
}

// =============================================================================
// Leader keys, remaps, and panel toggles
// =============================================================================

fn queue_test_push(app: &mut App, cwd: &str, count: usize) {
    queue_test_push_commits(
        app,
        cwd,
        (0..count)
            .map(|i| cm_core::vcs::VcsCommit {
                time: "2025-03-05 14:15:16 -0400".into(),
                author: "Example Author".into(),
                subject: format!("Change {i:02}: {} END", "日本語 message ".repeat(12)),
            })
            .collect(),
    );
}

fn queue_test_push_commits(app: &mut App, cwd: &str, commits: Vec<cm_core::vcs::VcsCommit>) {
    let plan = Box::new(cm_core::vcs::PreparedVcsPush::for_test(commits));
    let host = crate::state::HostId::local();
    let id = app.notify(
        super::notifications::Level::Info,
        "Awaiting confirmation".into(),
    );
    app.vcs_commands.insert((host.clone(), cwd.into()), id);
    app.vcs_pushes
        .push_back(super::vcs_confirm::PushConfirmation {
            host,
            cwd: cwd.into(),
            plan: crate::backend::vcs::Prepared::Legacy(plan),
        });
}

#[test]
fn vcs_confirmation_renders_metadata_truncates_and_scrolls() {
    use crate::config;
    use ratatui::style::Modifier;
    for (width, height) in [(40, 30), (80, 12), (80, 30), (140, 30)] {
        let mut d = TestDashboard::new(width, height);
        queue_test_push(&mut d.app, "/work/repo", 25);
        assert!(d.app.show_vcs_confirmation());
        let rendered = d.render();
        for text in [
            "Confirm push",
            "25 commits",
            "2025-03-05 14:15:16",
            "Example Author",
            "Change 00:",
            "…",
            "y/Enter",
            "Esc/Ctrl+C/n",
        ] {
            assert!(
                rendered.contains(text),
                "missing {text} at {width} columns:\n{rendered}"
            );
        }
        let buffer = d.terminal.backend().buffer();
        let style = |text| buffer[find_cell(buffer, text).unwrap()].style();
        let ui = &config::get().colors.ui;
        assert_eq!(style("25 commits").fg, Some(ui.attention_fg));
        assert_eq!(style("origin/main").fg, Some(ui.title_fg));
        assert_eq!(style("y/Enter").fg, Some(ui.attention_fg));
        for text in ["Commit time", "2025-03-05", "/work/repo", "Esc/Ctrl+C/n"] {
            assert!(style(text).add_modifier.contains(Modifier::DIM), "{text}");
        }
        assert!(style("Change 00:").add_modifier.contains(Modifier::BOLD));
        assert!(
            !style("Example Author")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(!rendered.contains("END"), "long subjects must be truncated");
        assert!(!rendered.contains("Change 24:"));
        assert!(d.press(KeyCode::End).is_none());
        let rendered = d.render();
        assert!(rendered.contains("Change 24:"), "{rendered}");
        assert!(!rendered.contains("Change 00:"));
        assert!(d.app.confirmation.is_some());
        assert_eq!(d.app.input_mode, InputMode::Normal);
        d.press(KeyCode::Home);
        assert!(d.render().contains("Change 00:"));
        // The bounded dialog does not grow to fill a wide terminal.
        if width == 140 {
            let (x, _) = find_cell(d.terminal.backend().buffer(), "Confirm push").unwrap();
            assert!(x > 10);
        }
    }
}

#[test]
fn tower_push_review_lists_commits_and_counts_unlisted_ones() {
    use crate::backend::vcs::{Outgoing, Plan, Prepared};
    let commit = |subject: &str| cm_core::vcs::VcsCommit {
        time: "2025-03-05 14:15:16 -0400".into(),
        author: "Example Author".into(),
        subject: subject.into(),
    };
    let mut d = TestDashboard::new(100, 30);
    d.app
        .vcs_pushes
        .push_back(super::vcs_confirm::PushConfirmation {
            host: crate::state::HostId::local(),
            cwd: "/work/repo".into(),
            plan: Prepared::Tower(Plan::for_test(Some(Outgoing {
                commits: vec![commit("Newest change"), commit("Older change")],
                total: 5,
            }))),
        });
    assert!(d.app.show_vcs_confirmation());
    let rendered = d.render();
    for text in [
        "5 commits",
        "example:repo (main)",
        "Example Author",
        "Newest change",
        "Older change",
        "… 3 older not listed",
    ] {
        assert!(rendered.contains(text), "missing {text}:\n{rendered}");
    }
}

#[test]
fn vcs_confirmation_packs_authors_across_the_whole_table() {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    for longest in ["Li", "日本語の長い名前 Author"] {
        let mut d = TestDashboard::new(140, 30);
        let commits = (0..25)
            .map(|i| cm_core::vcs::VcsCommit {
                time: "2025-03-05 14:15:16 -0400".into(),
                author: if i == 24 { longest.into() } else { "Li".into() },
                subject: format!("Change {i:02}"),
            })
            .collect();
        queue_test_push_commits(&mut d.app, "/work/repo", commits);
        d.app.show_vcs_confirmation();
        d.render();
        let buffer = d.terminal.backend().buffer();
        let author = find_cell(buffer, "Author").unwrap();
        let message = find_cell(buffer, "Message").unwrap();
        assert_eq!(
            message.0 - author.0,
            longest.width().max("Author".len()) as u16 + 2
        );
        d.press(KeyCode::End);
        let rendered = d.render();
        let buffer = d.terminal.backend().buffer();
        let row = find_cell(buffer, "Change 24").unwrap().1;
        let mut x = author.0;
        // TestBackend retains hidden continuation cells under wide glyphs;
        // inspect visible cells rather than flattening those cells into text.
        for c in longest.chars() {
            assert_eq!(buffer[(x, row)].symbol(), c.to_string(), "{rendered}");
            x += c.width().unwrap_or(0) as u16;
        }
        assert_eq!(find_cell(buffer, "Message").unwrap(), message);
    }
}

#[test]
fn vcs_confirmation_cancel_releases_checkout_and_preserves_queued_reviews() {
    for key in [KeyCode::Esc, KeyCode::Char('n')] {
        let mut d = TestDashboard::new(100, 30);
        queue_test_push(&mut d.app, "/work/first", 1);
        queue_test_push(&mut d.app, "/work/second", 1);
        d.app.input_mode = InputMode::Help;
        assert!(!d.app.show_vcs_confirmation());
        d.app.input_mode = InputMode::Normal;
        assert!(d.app.show_vcs_confirmation());
        assert!(d.press(key).is_none());
        assert!(
            !d.app
                .vcs_commands
                .contains_key(&(crate::state::HostId::local(), "/work/first".into()))
        );
        assert_eq!(d.app.vcs_pushes.len(), 1);
        assert!(d.app.show_vcs_confirmation());
        let Some(Action::VcsRun(push)) = d.press(KeyCode::Char('y')) else {
            panic!("expected reviewed push");
        };
        assert_eq!(push.cwd, "/work/second");
        assert!(d.app.vcs_pushes.is_empty());
    }
}

#[test]
fn vcs_commands_request_status_when_details_are_hidden() {
    let mut d = TestDashboard::new(120, 30);
    d.app.panels_initialized = true;
    d.app.detail_visible = false;
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    for key in ['p', 'l'] {
        d.press(KeyCode::Char(' '));
        d.press(KeyCode::Char('v'));
        let action = d.press(KeyCode::Char(key));
        assert_eq!(action.as_ref().map(Action::name), Some("VcsPrepare"));
        assert!(d.app.confirmation.is_none());
    }
}

#[test]
fn gone_upstream_warns_and_offers_republication() {
    let mut d = TestDashboard::new(160, 30);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.preview_visible = false;
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    let snap = cm_core::vcs::VcsSnapshot {
        outcome: cm_core::vcs::VcsOutcome::Ready,
        head: Some("main".into()),
        upstream: Some("origin/main".into()),
        upstream_gone: true,
        ..Default::default()
    };
    d.app.vcs.insert(
        (
            d.app.sessions[0].host.clone(),
            d.app.sessions[0].cwd.clone(),
        ),
        super::VcsSlot {
            view: super::VcsView::Snapshot(snap),
            ..Default::default()
        },
    );
    let out = d.render();
    assert!(out.contains("upstream gone"), "{out}");
    assert!(!out.contains('✓'), "{out}");
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('v'));
    assert!(matches!(
        d.press(KeyCode::Char('p')),
        Some(Action::VcsPrepare { push: true, .. })
    ));
    assert!(d.app.confirmation.is_none());
}

#[test]
fn space_v_p_prepares_a_push_and_the_detail_panel_shows_the_checkout() {
    let mut d = TestDashboard::new(160, 40);
    d.app.panels_initialized = true;
    d.app.detail_visible = true;
    d.app.preview_visible = false;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);

    // `s` is not a version-control key. The old status window is gone.
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('v'));
    d.press(KeyCode::Char('s'));
    assert!(!d.app.session_detail);
    assert!(d.app.pending_prefix.is_empty());

    let out = d.render();
    assert!(
        out.contains("reading"),
        "a spinner until the read lands: {out}"
    );
    assert!(d.app.vcs_spinner_phase().is_some());

    let snap = cm_core::vcs::VcsSnapshot {
        outcome: cm_core::vcs::VcsOutcome::Ready,
        system: Some("git".into()),
        head: Some("main".into()),
        upstream: Some("origin/main".into()),
        ahead: 2,
        behind: 0,
        dirty: false,
        ..Default::default()
    };
    d.app.vcs.insert(
        (
            d.app.sessions[0].host.clone(),
            d.app.sessions[0].cwd.clone(),
        ),
        super::VcsSlot {
            view: super::VcsView::Snapshot(snap),
            ..Default::default()
        },
    );
    assert!(d.app.vcs_spinner_phase().is_none());
    let out = d.render();
    assert!(out.contains("main"), "{out}");
    assert!(out.contains("origin/main"), "{out}");
    assert!(!out.contains("Version control"), "no status window: {out}");
    let ui = crate::config::get().colors.ui.clone();
    let value_style = |d: &TestDashboard, label: &str| {
        let buf = d.terminal.backend().buffer();
        let (x, y) = find_cell(buf, label).unwrap_or_else(|| panic!("{label} not drawn"));
        buf[(x + 9, y)].style()
    };
    // Ahead of the remote, and not behind it: `↑` is information. The zero
    // side is left off, the way lazygit draws it.
    assert!(out.contains("↑2"), "{out}");
    assert!(!out.contains('↓'), "{out}");
    assert!(!out.contains('✓'), "{out}");
    assert_eq!(value_style(&d, "Sync").fg, Some(ui.header_fg));

    // Behind the remote needs attention. A dirty tree does too, on its own row.
    let behind = cm_core::vcs::VcsSnapshot {
        outcome: cm_core::vcs::VcsOutcome::Ready,
        system: Some("git".into()),
        head: Some("main".into()),
        upstream: Some("origin/main".into()),
        ahead: 0,
        behind: 4,
        dirty: true,
        ..Default::default()
    };
    d.app.vcs.insert(
        (
            d.app.sessions[0].host.clone(),
            d.app.sessions[0].cwd.clone(),
        ),
        super::VcsSlot {
            view: super::VcsView::Snapshot(behind),
            ..Default::default()
        },
    );
    let out = d.render();
    assert!(out.contains("↓4"), "{out}");
    assert!(!out.contains('↑'), "{out}");
    assert_eq!(value_style(&d, "Sync").fg, Some(ui.attention_fg));
    assert_eq!(value_style(&d, "Tree").fg, Some(ui.attention_fg));
    assert!(out.contains("dirty"), "{out}");
    assert!(
        !out.contains("Operation"),
        "the operation shares the tree row"
    );

    // Ahead and behind is an error: a fast-forward pull cannot land.
    let diverged = cm_core::vcs::VcsSnapshot {
        outcome: cm_core::vcs::VcsOutcome::Ready,
        head: Some("main".into()),
        upstream: Some("origin/main".into()),
        ahead: 2,
        behind: 4,
        ..Default::default()
    };
    d.app.vcs.insert(
        (
            d.app.sessions[0].host.clone(),
            d.app.sessions[0].cwd.clone(),
        ),
        super::VcsSlot {
            view: super::VcsView::Snapshot(diverged),
            ..Default::default()
        },
    );
    let out = d.render();
    assert!(out.contains("↑2 ↓4"), "{out}");
    assert_eq!(value_style(&d, "Sync").fg, Some(ui.error_fg));
    // The down arrow is its own span, past `↑2 `.
    let buf = d.terminal.backend().buffer();
    let (x, y) = find_cell(buf, "Sync").expect("sync row");
    assert_eq!(buf[(x + 9 + 3, y)].symbol(), "↓");
    assert_eq!(buf[(x + 9 + 3, y)].style().fg, Some(ui.error_fg));

    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('v'));
    let prepare = d.press(KeyCode::Char('p'));
    assert!(matches!(
        prepare,
        Some(Action::VcsPrepare { push: true, .. })
    ));
    assert!(d.app.confirmation.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);

    let rebasing = cm_core::vcs::VcsSnapshot {
        outcome: cm_core::vcs::VcsOutcome::Ready,
        head: Some("main".into()),
        upstream: Some("origin/main".into()),
        dirty: true,
        operation: Some("rebase".into()),
        ..Default::default()
    };
    d.app.vcs.insert(
        (
            d.app.sessions[0].host.clone(),
            d.app.sessions[0].cwd.clone(),
        ),
        super::VcsSlot {
            view: super::VcsView::Snapshot(rebasing.clone()),
            ..Default::default()
        },
    );
    let out = d.render();
    assert!(out.contains("dirty, rebase"), "{out}");
    assert!(!out.contains("Operation"), "{out}");
    assert_eq!(value_style(&d, "Tree").fg, Some(ui.error_fg));
    assert!(
        out.contains("not checked"),
        "zero ahead and behind without a remote check stays unverified: {out}"
    );
    assert!(!out.contains('✓'), "{out}");

    let mut checked = rebasing;
    checked.remote_check = cm_core::vcs::RemoteCheck::Checked {
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs(),
    };
    d.app.vcs.insert(
        (
            d.app.sessions[0].host.clone(),
            d.app.sessions[0].cwd.clone(),
        ),
        super::VcsSlot {
            view: super::VcsView::Snapshot(checked),
            ..Default::default()
        },
    );
    let out = d.render();
    assert!(
        out.contains('✓'),
        "nothing to push or pull after a recent check is a check: {out}"
    );
    assert!(!out.contains("not checked"), "{out}");
}

#[test]
fn space_t_s_opens_the_session_record() {
    let mut d = TestDashboard::new(160, 30);
    d.app.panels_initialized = true;
    d.app.preview_visible = false;
    let mut s = session(1, "/home/test/proj", SessionStatus::Idle);
    s.name = Some("named".into());
    s.child_pid = Some(4242);
    s.context_tokens = Some(1000);
    s.first_prompt = Some("open the gate".into());
    s.terminfo = Some("xterm-256color".into());
    d.app.terminfo = Some("xterm-kitty".into());
    d.set_sessions(vec![s]);

    d.render();
    assert!(
        !d.app.session_detail,
        "the record stays closed until Space t s"
    );

    d.press_toggle('s');
    assert!(d.app.session_detail, "Space t s opens the session record");
    let out = d.render();
    // Sentinels from this session, not a checklist of which panel owns a
    // label. The side panel may show the pid; the record is what surfaces the
    // terminfo mismatch and the first prompt.
    assert!(
        out.contains("open the gate"),
        "the record shows the session's first prompt: {out}"
    );
    assert!(
        out.contains("xterm-256color"),
        "the record shows the terminfo the session renders against: {out}"
    );
    assert!(
        out.contains("not yours (xterm-kitty)"),
        "a terminfo that is not this dashboard's is named: {out}"
    );

    // `j` is handled by the record. When the record fits the popup, the next
    // draw clamps the offset back.
    d.press(KeyCode::Char('j'));
    assert_eq!(d.app.session_detail_scroll, 1);
    d.render();
    assert_eq!(
        d.app.session_detail_scroll, 0,
        "scroll clamps when the record fits"
    );

    // `q` closes the record. It must not quit the dashboard.
    d.press(KeyCode::Char('q'));
    assert!(!d.app.session_detail);
    assert!(!d.app.should_quit);
}

#[test]
fn session_record_end_reaches_wrapped_fields() {
    let mut d = TestDashboard::new(40, 18);
    d.app.panels_initialized = true;
    d.app.preview_visible = false;
    let mut s = session(1, "/tmp/project", SessionStatus::Idle);
    s.child_pid = Some(4242);
    s.first_prompt = Some("record-sentinel".into());
    s.terminfo = Some("xterm-256color".into());
    d.app.terminfo = Some("xterm-kitty".into());
    d.set_sessions(vec![s]);
    d.press_toggle('s');
    d.press(KeyCode::End);
    let out = d.render();
    assert!(out.contains("record-sentinel"), "{out}");
    assert!(d.app.session_detail_scroll > 0);
    d.press(KeyCode::Home);
    assert!(d.render().contains("4242"));
}

#[test]
fn space_t_v_toggles_preview_visibility() {
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let out = d.render();
    assert!(out.contains("Terminal Preview"));
    assert!(d.app.preview_visible);

    d.press_toggle('v');
    assert!(d.app.pending_prefix.is_empty());
    assert!(!d.app.preview_visible);
    let out = d.render();
    assert!(!out.contains("Terminal Preview"));

    d.press_toggle('v');
    assert!(d.app.preview_visible);
    let out = d.render();
    assert!(out.contains("Terminal Preview"));
}

#[test]
fn leader_d_toggles_detail_visibility() {
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let out = d.render();
    assert!(out.contains("Detail"));
    assert!(d.app.detail_visible);

    d.press_toggle('d');
    assert!(!d.app.detail_visible);
    let out = d.render();
    assert!(!out.contains("Detail"));
}

#[test]
fn manual_toggle_overrides_small_viewport() {
    // Even if the viewport would auto-hide the preview at startup,
    // manually toggling it on should still make it render.
    let mut d = TestDashboard::new(120, 12);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    let out = d.render();
    assert!(!out.contains("Terminal Preview"), "auto-hidden at startup");
    assert!(!d.app.preview_visible);

    d.press_toggle('v');
    assert!(d.app.preview_visible);
    let out = d.render();
    assert!(
        out.contains("Terminal Preview"),
        "manual toggle wins over viewport"
    );
}

#[test]
fn leader_cancels_on_unknown_key() {
    let mut d = TestDashboard::new(120, 24);
    d.press(KeyCode::Char(' '));
    assert!(!d.app.pending_prefix.is_empty());
    // Unknown leader sequence: consume the key, clear pending, no action.
    // 'q' isn't a registered leader binding (top-level 'q' quits, but the
    // leader namespace ignores it).
    d.press(KeyCode::Char('q'));
    assert!(d.app.pending_prefix.is_empty());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    // Falling through to top-level 'q' would quit; the leader handler
    // swallows the key, so the dashboard stays open.
    assert!(!d.app.should_quit);
}

#[test]
fn leader_then_unbound_key_does_not_fall_through_to_destructive_command() {
    // Safety: `Space` (a prefix) followed by an unbound key must be swallowed,
    // never reinterpreted as the single-key command (here `X` = kill).
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.press(KeyCode::Char(' '));
    assert!(!d.app.pending_prefix.is_empty());
    let action = d.press(KeyCode::Char('X'));
    assert!(action.is_none(), "Space X must not kill the session");
    assert!(d.app.pending_prefix.is_empty());
}

#[test]
fn remapped_key_dispatches_and_frees_old_default() {
    use crate::config::KeyBinding;
    let mut cfg = std::collections::HashMap::new();
    cfg.insert("kill".to_string(), KeyBinding::One("delete".to_string()));
    cfg.insert(
        "dismiss_notification".to_string(),
        KeyBinding::One("n".to_string()),
    );
    let (keymap, warnings) = super::keymap::Keymap::from_config(&cfg);
    assert!(warnings.is_empty(), "{warnings:?}");

    let mut d = TestDashboard::new(120, 15);
    d.app.keymap = keymap;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);

    d.app.set_status("Test notification".into(), true);
    assert!(!d.render().contains("dismiss oldest"));
    assert!(d.press(KeyCode::Char('x')).is_none());
    assert!(d.render().contains("Test notification"));
    assert!(d.press(KeyCode::Char('n')).is_none());
    assert!(!d.render().contains("Test notification"));

    // The old default `X` no longer kills.
    assert!(d.press(KeyCode::Char('X')).is_none());
    // The remapped Delete does.
    match d.press(KeyCode::Delete) {
        Some(Action::KillSession { .. }) => {}
        other => panic!("expected KillSession from remapped key, got {other:?}"),
    }
}

#[test]
fn three_chord_sequence_waits_then_dispatches() {
    use crate::config::KeyBinding;
    let mut cfg = std::collections::HashMap::new();
    cfg.insert(
        "restart".to_string(),
        KeyBinding::One("space v e".to_string()),
    );
    let (keymap, warnings) = super::keymap::Keymap::from_config(&cfg);
    assert!(warnings.is_empty(), "{warnings:?}");

    let mut d = TestDashboard::new(120, 15);
    d.app.keymap = keymap;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);

    d.press(KeyCode::Char(' '));
    assert_eq!(d.app.pending_prefix.len(), 1);
    d.press(KeyCode::Char('v'));
    assert_eq!(d.app.pending_prefix.len(), 2);
    let out = d.render();
    assert!(
        out.contains("restart"),
        "which-key should list the third chord: {out}"
    );
    d.press(KeyCode::Char('e'));
    assert!(d.app.pending_prefix.is_empty());
}

#[test]
fn remapped_leader_completes_sequence() {
    use crate::config::KeyBinding;
    let mut cfg = std::collections::HashMap::new();
    // Move "restart selected" onto a custom `, r` prefix sequence.
    cfg.insert("restart".to_string(), KeyBinding::One("; r".to_string()));
    let (keymap, warnings) = super::keymap::Keymap::from_config(&cfg);
    assert!(warnings.is_empty(), "{warnings:?}");

    let mut d = TestDashboard::new(120, 15);
    d.app.keymap = keymap;
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);

    // `;` is now a prefix; `r` completes it. (No assertion on the restart side
    // effect — just that the sequence is recognized and consumed cleanly.)
    d.press(KeyCode::Char(';'));
    assert!(!d.app.pending_prefix.is_empty());
    d.press(KeyCode::Char('r'));
    assert!(d.app.pending_prefix.is_empty());
}

// =============================================================================
// Keep-awake
// =============================================================================

#[test]
fn space_z_toggles_prevent_sleep() {
    if !crate::sleep::supported() {
        return; // No backend on this system — see prevent_sleep_disabled_when_unsupported.
    }
    let mut d = TestDashboard::new(120, 10);
    // Default is enabled, and with no sessions there's no inhibitor running.
    assert!(d.app.prevent_sleep_enabled);
    assert!(!d.app.sleep_inhibitor.is_active());

    // Toggle off. Keep-awake is unbound in DEFAULTS; the command still exists.
    d.app.toggle_prevent_sleep();
    assert!(!d.app.prevent_sleep_enabled);
    assert!(!d.app.sleep_inhibitor.is_active());

    d.app.toggle_prevent_sleep();
    assert!(d.app.prevent_sleep_enabled);
}

#[test]
fn prevent_sleep_default_matches_support() {
    let d = TestDashboard::new(80, 10);
    assert_eq!(d.app.prevent_sleep_enabled, crate::sleep::supported());
}

/// Keep-awake is about *this* machine's power state. A remote session runs in
/// the far host's pty pool and neither notices nor cares whether the laptop
/// watching it sleeps, so caffeinating for one burns battery for nothing.
#[test]
fn a_busy_remote_session_does_not_keep_this_machine_awake() {
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 10);
    let mut remote = session(1, "/srv/proj", SessionStatus::Active);
    remote.host = HostId("box".into());
    remote.pool_session = Some("miao-box-1".into());
    d.set_sessions(vec![remote.clone()]);
    assert!(remote.status.is_busy(), "the row is busy, just not ours");
    assert!(
        !d.app.has_active_session(),
        "a remote session must not hold the inhibitor"
    );

    // The same status on this machine does keep it awake — the gate is locality,
    // not a narrower reading of "busy".
    d.set_sessions(vec![
        remote,
        session(2, "/home/test/here", SessionStatus::Active),
    ]);
    assert!(d.app.has_active_session());
}

#[test]
fn user_idled_tasks_do_not_inhibit_sleep() {
    // A user-idled background task must release the sleep inhibitor.
    let mut d = TestDashboard::new(120, 10);
    let mut task = session(1, "/home/test/a", SessionStatus::BackgroundActive);
    task.background_commands = vec!["r3 watch review_abc".into()];
    super::tasks::apply_idle_commands(
        &mut task,
        &[super::tasks::TaskRule::new("r3 watch *", true)],
    );
    d.set_sessions(vec![task]);
    assert!(
        !d.app.has_active_session(),
        "Idle must not count as an active (busy) session"
    );

    if !crate::sleep::supported() {
        return; // Can't exercise the real inhibitor without a backend binary.
    }

    // With the toggle on, reconciling the inhibitor for a Idle-only
    // set must leave caffeinate stopped.
    d.app.prevent_sleep_enabled = true;
    d.app.update_sleep_inhibitor();
    assert!(
        !d.app.sleep_inhibitor.is_active(),
        "Idle session must not spin up the sleep inhibitor"
    );

    // Positive control: a genuinely busy (Active) session *does* inhibit sleep,
    // so the assertion above is testing the Idle exclusion — not a
    // globally-disabled inhibitor.
    d.set_sessions(vec![session(2, "/home/test/b", SessionStatus::Active)]);
    d.app.update_sleep_inhibitor();
    assert!(
        d.app.sleep_inhibitor.is_active(),
        "an Active session should inhibit sleep (positive control)"
    );
    d.app.sleep_inhibitor.disable(); // reap the spawned caffeinate
}

#[test]
fn unsupported_keep_awake_saves_the_preference_and_reports_why_it_is_inactive() {
    if crate::sleep::supported() {
        return; // Only meaningful on systems missing the inhibitor binary.
    }
    let mut d = TestDashboard::new(80, 10);
    assert!(!d.app.prevent_sleep_enabled, "default off when unsupported");

    d.press_toggle('z');
    assert_eq!(d.app.extra_prefs.prevent_sleep, Some(true));
    assert!(!d.app.sleep_inhibitor.is_active());
    assert!(d.app.status_is_error, "an error message is shown");
    let msg = d.app.status_msg.as_deref().unwrap_or("");
    assert!(
        msg.contains(crate::sleep::missing_reason()),
        "status explains why keep-awake is inactive: {msg}"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn keep_awake_indicator_renders_in_header() {
    if !crate::sleep::supported() {
        return; // No binary on PATH — indicator is hidden, nothing to assert.
    }
    let mut d = TestDashboard::new(120, 10);
    // Enabled but no active session → inhibitor idle → no icon at all.
    let out = d.render();
    assert!(!out.contains('\u{2615}'), "no icon when idle: {out}");

    // A busy session with the feature on spins up caffeinate → bare "☕".
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    d.app.update_sleep_inhibitor();
    let out = d.render();
    assert!(out.contains('\u{2615}'), "coffee icon when active: {out}");

    // Toggle the feature off → inhibitor released → icon disappears again.
    d.app.toggle_prevent_sleep();
    let out = d.render();
    assert!(!out.contains('\u{2615}'), "no icon when disabled: {out}");

    d.app.sleep_inhibitor.disable(); // reap any spawned caffeinate
}

// =============================================================================
// Structural keys, and scrolling the preview
// =============================================================================

#[test]
fn ctrl_n_and_ctrl_p_navigate_rows() {
    let mut d = TestDashboard::new(120, 15);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Active),
        session(2, "/home/test/b", SessionStatus::Active),
        session(3, "/home/test/c", SessionStatus::Active),
    ]);
    assert_eq!(d.selected(), Some(0));

    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(d.selected(), Some(1));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(d.selected(), Some(2));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(d.selected(), Some(1));
}

#[test]
fn ctrl_c_quits_from_any_mode() {
    let mut d = TestDashboard::new(120, 10);
    d.app.input_mode = InputMode::Picker;
    assert!(!d.app.should_quit);
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(d.app.should_quit);
}

#[test]
fn unknown_builtin_prefix_sequences_never_fall_through_to_session_actions() {
    let mut d = TestDashboard::new(80, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    for prefix in ['g', ' '] {
        assert!(d.press(KeyCode::Char(prefix)).is_none());
        assert!(d.press(KeyCode::Char('X')).is_none());
        assert!(!d.app.pending_g);
        assert!(d.app.pending_prefix.is_empty());
    }
    // Subsequent standalone X still works after either sequence cancels.
    assert!(matches!(
        d.press(KeyCode::Char('X')),
        Some(Action::KillSession { .. })
    ));
}

#[test]
fn help_can_reach_every_shortcut_on_an_ordinary_terminal() {
    let mut d = TestDashboard::new(80, 24);
    d.press(KeyCode::Char('?'));
    let out = d.render();
    assert!(out.contains("Navigation"), "{out}");
    d.press(KeyCode::Char('G'));
    let out = d.render();
    assert!(out.contains("Rebind via [keybinds]"), "{out}");
    assert!(out.contains("dismiss the oldest notification"), "{out}");
    assert_eq!(d.app.input_mode, InputMode::Help);
    assert!(d.app.help_scroll > 0);
    d.press(KeyCode::Home);
    d.render();
    assert_eq!(d.app.help_scroll, 0);
    message_mouse(&mut d, MouseEventKind::ScrollDown, (20, 10));
    d.render();
    assert!(d.app.help_scroll > 0);
    d.press(KeyCode::Esc);
    d.press(KeyCode::Char('?'));
    d.render();
    assert_eq!(d.app.help_scroll, 0, "reopening starts at the beginning");
}

#[test]
fn confirmation_keys_accept_reject_or_keep_the_overlay_open() {
    use crossterm::event::KeyEventKind;
    for key in [
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    ] {
        let mut d = TestDashboard::new(80, 24);
        d.app.confirm_action(
            "Restart sessions?".into(),
            "restart",
            Action::RestartAll { sessions: vec![] },
        );
        assert!(matches!(
            d.app.handle_key(key),
            Some(Action::RestartAll { .. })
        ));
        assert!(d.app.confirmation.is_none());
        assert!(!d.app.should_quit);
    }
    for key in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let mut d = TestDashboard::new(80, 24);
        d.app.confirm_action(
            "Restart sessions?".into(),
            "restart",
            Action::RestartAll { sessions: vec![] },
        );
        assert!(d.app.handle_key(key).is_none());
        assert!(d.app.confirmation.is_none());
        assert!(!d.app.should_quit, "Ctrl+C rejects without quitting");
        assert!(
            d.app
                .handle_key(KeyEvent::new_with_kind(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Repeat,
                ))
                .is_none()
        );
        assert!(
            !d.app.should_quit,
            "holding Ctrl+C must not turn rejection into quit"
        );
    }
    let mut d = TestDashboard::new(80, 24);
    d.app.confirm_action(
        "Restart sessions?".into(),
        "restart",
        Action::RestartAll { sessions: vec![] },
    );
    for key in [
        KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release),
    ] {
        assert!(d.app.handle_key(key).is_none());
        assert!(d.app.confirmation.is_some(), "{key:?} must be ignored");
        assert!(!d.app.should_quit);
    }
}

#[test]
fn releasing_or_adding_unbound_modifiers_cannot_execute_session_actions() {
    use crossterm::event::KeyEventKind;
    let mut d = TestDashboard::new(80, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    let release = KeyEvent::new_with_kind(
        KeyCode::Char('X'),
        KeyModifiers::SHIFT,
        KeyEventKind::Release,
    );
    assert!(d.app.handle_key(release).is_none());
    assert!(
        d.app
            .handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SUPER))
            .is_none()
    );
    assert!(
        d.app
            .handle_key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            ))
            .is_none()
    );
    assert!(!d.app.should_quit);
    // An enhanced base-codepoint + Shift event still reaches the capital-X action.
    assert!(matches!(
        d.app
            .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::SHIFT)),
        Some(Action::KillSession { .. })
    ));
}

#[test]
fn help_overlay_opens_and_dismisses() {
    let mut d = TestDashboard::new(120, 30);
    d.press(KeyCode::Char('?'));
    assert_eq!(d.app.input_mode, InputMode::Help);
    let out = d.render();
    assert!(out.contains("Keybindings"));

    // Any key dismisses the help overlay.
    d.press(KeyCode::Char('x'));
    assert_eq!(d.app.input_mode, InputMode::Normal);
}

#[test]
fn ctrl_u_scrolls_preview() {
    let mut d = TestDashboard::new(120, 30);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Active)]);
    // Fake enough preview content to allow scrolling
    d.app.preview_text = Some(
        (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    d.app.preview_window_id = Some(WindowId::from(100));

    assert_eq!(d.app.preview_scroll, 0);

    // Ctrl-u scrolls up
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(d.app.preview_scroll, 8);

    // Ctrl-d scrolls back down
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(d.app.preview_scroll, 0);

    // Ctrl-d at 0 stays at 0
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(d.app.preview_scroll, 0);
}

// =============================================================================
// The ANSI parser
// =============================================================================

#[test]
fn ansi_to_lines_basic() {
    use ratatui::style::{Color, Modifier};

    let lines = ansi_to_lines("\x1b[31mhello\x1b[0m world");
    assert_eq!(lines.len(), 1);
    let spans: Vec<_> = lines[0].spans.iter().collect();
    assert_eq!(spans[0].content, "hello");
    assert_eq!(spans[0].style.fg, Some(Color::Red));
    assert_eq!(spans[1].content, " world");
    assert_eq!(spans[1].style.fg, None);

    let lines = ansi_to_lines("\x1b[1;94mtitle\x1b[0m");
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::LightBlue));
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn ansi_to_lines_handles_multiple_lines() {
    let lines = ansi_to_lines("a\nb\nc");
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].spans[0].content, "a");
    assert_eq!(lines[1].spans[0].content, "b");
    assert_eq!(lines[2].spans[0].content, "c");
}

#[test]
fn ansi_to_lines_extended_colors() {
    use ratatui::style::Color;

    let lines = ansi_to_lines("\x1b[38;5;202mx\x1b[0m");
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Indexed(202)));

    let lines = ansi_to_lines("\x1b[38;2;10;20;30mx\x1b[0m");
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(10, 20, 30)));

    let lines = ansi_to_lines("\x1b[48;5;7my\x1b[0m");
    assert_eq!(lines[0].spans[0].style.bg, Some(Color::Indexed(7)));

    // Modern ':' sub-parameter form — what `kitten @ get-text --ansi`
    // actually emits. Must produce the same color as the ';' form.
    let lines = ansi_to_lines("\x1b[38:2:215:119:87mz\x1b[0m");
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(215, 119, 87)));

    let lines = ansi_to_lines("\x1b[48:5:202mw\x1b[0m");
    assert_eq!(lines[0].spans[0].style.bg, Some(Color::Indexed(202)));
}

#[test]
fn ansi_to_lines_strips_osc_and_charset() {
    let lines = ansi_to_lines("\x1b]0;title\x07hello");
    assert_eq!(lines[0].spans[0].content, "hello");

    // Charset designator: ESC ( B selects ASCII; 'B' must not leak as text.
    let lines = ansi_to_lines("\x1b(Bhello");
    assert_eq!(lines[0].spans[0].content, "hello");
}

// =============================================================================
// Readline keybinds in the pickers
// =============================================================================

#[test]
fn picker_readline_ctrl_a_and_e() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    // Start with "~/a", cursor at end.
    let cursor_end = d.app.picker.as_ref().unwrap().picker.input.cursor();
    assert_eq!(cursor_end, picker_input_text(&d.app).len());

    // Ctrl-A → beginning of line.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 0);

    // Ctrl-E → end of line.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(
        d.app.picker.as_ref().unwrap().picker.input.cursor(),
        cursor_end
    );
}

#[test]
fn picker_readline_ctrl_w_deletes_prev_word() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "/foo/bar".chars() {
        d.press(KeyCode::Char(c));
    }
    // Ctrl-W deletes "bar".
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(picker_input_text(&d.app), "/foo/");
}

#[test]
fn picker_readline_ctrl_b_and_f_move_cursor() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "abc".chars() {
        d.press(KeyCode::Char(c));
    }
    // Cursor at end = 3. Ctrl-B twice → cursor 1.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 1);
    // Insert 'X' in the middle.
    d.press(KeyCode::Char('X'));
    assert_eq!(picker_input_text(&d.app), "aXbc");
    // Ctrl-F → cursor moves right past 'b'.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 3);
}

#[test]
fn picker_readline_ctrl_k_and_u_kill_lines() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "hello-world".chars() {
        d.press(KeyCode::Char(c));
    }
    // Move to position 5 (after "hello").
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    for _ in 0..5 {
        d.app
            .handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    }
    // Ctrl-K kills to end → "hello".
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
    assert_eq!(picker_input_text(&d.app), "hello");
    // Ctrl-U kills to start → "".
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(picker_input_text(&d.app), "");
}

#[test]
fn workdir_picker_ctrl_d_deletes_highlighted_recent() {
    let mut d = TestDashboard::new(120, 15);
    d.app.recent_cwds = vec![
        "/home/test/alpha".to_string(),
        "/home/test/beta".to_string(),
        "/tmp/work".to_string(),
    ];
    d.press(KeyCode::Char('O'));
    // Drop the picker's pre-seeded text so the full recent list shows.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    // Highlight the middle entry, then Ctrl-D drops it from the list and the picker.
    d.press(KeyCode::Down);
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(
        d.app.recent_cwds,
        vec!["/home/test/alpha".to_string(), "/tmp/work".to_string()]
    );
    let picker = &d.app.picker.as_ref().unwrap().picker;
    assert_eq!(picker.items.len(), 2);
    assert_eq!(picker.items[0].payload.as_deref(), Some("/home/test/alpha"));
    assert_eq!(picker.items[1].payload.as_deref(), Some("/tmp/work"));
    // Cursor stays at index 1 (now pointing at "/tmp/work").
    assert_eq!(picker.cursor, 1);
}

/// `Ctrl-d` follows the host the picker is targeting, not the machine the
/// dashboard runs on. The list belongs to whoever launched into those dirs, so
/// a remote (or pooled-localhost) host is told to forget the entry and the
/// cached copy the picker draws from is edited to match — the row goes on the
/// keystroke, never on the round trip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workdir_picker_ctrl_d_forgets_on_the_targeted_host() {
    use crate::backend::{Backend, ConnState, RemoteBackend};
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 15);
    let host = HostId("box".into());
    let remote = RemoteBackend::unconnected_for_tests(host.clone(), Vec::new());
    // Connected, so the delete has somewhere to land. The backend has no live
    // connection task, so the request itself is dropped on the floor — what is
    // under test is that the dashboard *sends* it and stops drawing the row.
    remote.simulate_link_for_tests(ConnState::Connected, true);
    d.app.backends.push(Backend::Remote(remote));
    d.app.extra_prefs.host_order = Some(vec![host.0.clone(), "local".into()]);
    // Seed the per-host cache the picker renders from, standing in for a
    // `ListRecentDirs` that has already come back.
    d.app.recent_dirs_cache.insert(
        host.clone(),
        vec!["~/alpha".to_string(), "~/beta".to_string()],
    );
    // The local list is untouched throughout: it is a different host's.
    d.app.recent_cwds = vec!["/home/test/alpha".to_string()];
    let mut selected = session(1, "~/alpha", SessionStatus::Idle);
    selected.host = host.clone();
    d.set_sessions(vec![selected]);

    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

    // Rebuilding must not reintroduce the focused directory after deletion.
    d.app.sync_workdir_picker_list();
    let picker = &d.app.picker.as_ref().unwrap().picker;
    assert_eq!(picker.items.len(), 1);
    assert_eq!(picker.items[0].payload.as_deref(), Some("~/beta"));
    // And the cache agrees, so reopening the picker doesn't resurrect it.
    assert_eq!(d.app.recent_dirs_cache[&host], vec!["~/beta".to_string()]);
    assert_eq!(d.app.recent_cwds, vec!["/home/test/alpha".to_string()]);
}

/// A host we can't reach can't be told, and dropping the row anyway would be a
/// promise the next re-seed takes straight back. So the row stays.
#[test]
fn workdir_picker_ctrl_d_holds_when_the_host_is_unreachable() {
    use crate::backend::{Backend, RemoteBackend};
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 15);
    let host = HostId("box".into());
    d.app
        .backends
        .push(Backend::Remote(RemoteBackend::unconnected_for_tests(
            host.clone(),
            Vec::new(),
        )));
    d.app.extra_prefs.host_order = Some(vec![host.0.clone(), "local".into()]);
    d.app.recent_dirs_cache.insert(
        host.clone(),
        vec!["~/alpha".to_string(), "~/beta".to_string()],
    );

    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

    let picker = &d.app.picker.as_ref().unwrap().picker;
    assert_eq!(picker.items.len(), 2);
    assert_eq!(
        d.app.recent_dirs_cache[&host],
        vec!["~/alpha".to_string(), "~/beta".to_string()]
    );
}

#[test]
fn workdir_picker_ctrl_d_with_empty_list_is_noop() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "abc".chars() {
        d.press(KeyCode::Char(c));
    }
    // No recents → Ctrl-D shouldn't crash, shouldn't touch text input.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(picker_input_text(&d.app), "abc");
}

#[test]
fn picker_readline_alt_b_and_f_word_motion() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "foo/bar/baz".chars() {
        d.press(KeyCode::Char(c));
    }
    // Alt-B jumps to start of last word ("baz"), index 8.
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 8);
    // Alt-B again → start of "bar" (index 4).
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 4);
    // Alt-F jumps forward over "bar" (ends at 7, before '/').
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT));
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 7);
}

// =============================================================================
// Restart: confirming, rejecting, restart-all
// =============================================================================

#[test]
fn disconnected_codex_sessions_can_restart_selected_and_all() {
    use cm_core::agents::codex::CodexMode;

    for key in ['e', 'E'] {
        let mut d = TestDashboard::new(120, 20);
        let mut row = session(1, "/path/to/project", SessionStatus::Starting);
        row.agent = crate::agent::AgentKind::Codex;
        row.codex_mode = CodexMode::AppServer;
        row.codex_connected = Some(false);
        row.codex_control = true;
        d.set_sessions(vec![row]);
        assert_eq!(d.app.upgrade_blocker(&crate::state::HostId::local()), None);
        d.press(KeyCode::Char(' '));
        d.press(KeyCode::Char(key));
        assert!(
            d.app.confirmation.is_some(),
            "Space {key} must allow recovering a disconnected Codex session"
        );
        let specs = match d.press(KeyCode::Char('y')) {
            Some(Action::RestartSession(spec)) => vec![spec],
            Some(Action::RestartAll { sessions }) => sessions,
            other => panic!("expected restart action, got {other:?}"),
        };
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].session_id, "sess-1");
        assert!(
            specs[0].kill_old,
            "cleanup must precede resuming the thread"
        );
    }
}

#[test]
fn restart_requires_a_saved_session_id_in_every_status() {
    for status in SessionStatus::ALL {
        for key in ['e', 'E'] {
            let mut d = TestDashboard::new(120, 20);
            let mut row = session(1, "/path/to/project", status.clone());
            row.session_id = None;
            d.set_sessions(vec![row]);
            d.press(KeyCode::Char(' '));
            d.press(KeyCode::Char(key));
            assert!(d.app.confirmation.is_none(), "{status:?}, {key}");
            assert!(d.app.status_is_error);
        }
    }
}

/// `Space e` on an idle session opens a confirmation dialog without firing
/// the action. `y` then yields a RestartSession action carrying the session
/// metadata; the dashboard returns to Normal mode.
#[test]
fn space_e_on_idle_session_confirms_then_restarts() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Idle)]);

    // Space e — should open confirm dialog, no action yet.
    d.press(KeyCode::Char(' '));
    let action = d.press(KeyCode::Char('e'));
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_some());

    // y confirms — returns RestartSession action and exits Confirm mode.
    let action = d.press(KeyCode::Char('y'));
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_none());
    match action {
        Some(Action::RestartSession(spec)) => {
            assert_eq!(spec.window_id, Some(WindowId::from(100)));
            assert_eq!(spec.cwd, "/home/test/proj");
            assert_eq!(spec.session_id, "sess-1");
        }
        _ => panic!("expected RestartSession action, got {:?}", action),
    }
}

#[test]
fn restart_selected_and_all_accept_every_status_after_confirmation() {
    for status in SessionStatus::ALL {
        for key in ['e', 'E'] {
            let mut d = TestDashboard::new(120, 20);
            d.set_sessions(vec![session(1, "/path/to/project", status.clone())]);
            d.press(KeyCode::Char(' '));
            assert!(d.press(KeyCode::Char(key)).is_none());
            assert!(d.app.confirmation.is_some(), "{status:?}, {key}");
            let specs = match d.press(KeyCode::Char('y')) {
                Some(Action::RestartSession(spec)) => vec![spec],
                Some(Action::RestartAll { sessions }) => sessions,
                other => panic!("expected restart for {status:?}, {key}: {other:?}"),
            };
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].session_id, "sess-1");
            assert!(specs[0].kill_old);
        }
    }
}

#[test]
fn confirm_dialog_cancels_on_n() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Idle)]);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('e'));
    assert!(d.app.confirmation.is_some());
    assert_eq!(d.app.input_mode, InputMode::Normal);

    let action = d.press(KeyCode::Char('n'));
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_none());
}

#[test]
fn confirm_dialog_cancels_on_esc() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Idle)]);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('e'));
    let action = d.press(KeyCode::Esc);
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_none());
}

#[test]
fn confirm_dialog_renders_prompt() {
    let mut d = TestDashboard::new(120, 24);
    d.set_sessions(vec![session(1, "/home/test/proj", SessionStatus::Idle)]);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('e'));
    let out = d.render();
    assert!(out.contains("Confirm"), "should show confirm dialog title");
    assert!(
        out.contains("Restart session"),
        "should show restart prompt"
    );
    assert!(out.contains("y/Enter"), "should show confirm hint");
    assert!(
        out.contains("Esc/Ctrl+C/n"),
        "should show cancellation hint"
    );
    assert!(!out.contains("y/Y"), "uppercase Y is not an acceptance key");
}

/// `Space E` with all idle sessions queues a RestartAll action whose specs
/// cover every session.
#[test]
fn space_shift_e_restarts_all_when_all_idle() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::Idle),
    ]);
    d.press(KeyCode::Char(' '));
    let action = d.press(KeyCode::Char('E'));
    assert!(action.is_none());
    assert!(d.app.confirmation.is_some());
    assert_eq!(d.app.input_mode, InputMode::Normal);

    let action = d.press(KeyCode::Char('y'));
    match action {
        Some(Action::RestartAll { sessions }) => {
            assert_eq!(sessions.len(), 3);
            let mut wids: Vec<WindowId> = sessions
                .iter()
                .filter_map(|s| s.window_id.clone())
                .collect();
            wids.sort();
            assert_eq!(
                wids,
                vec![
                    WindowId::from(100),
                    WindowId::from(200),
                    WindowId::from(300)
                ]
            );
        }
        _ => panic!("expected RestartAll, got {:?}", action),
    }
}

#[test]
fn space_shift_e_restarts_mixed_idle_and_active_sessions() {
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Active),
    ]);
    d.press(KeyCode::Char(' '));
    let action = d.press(KeyCode::Char('E'));
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_some());
    match d.press(KeyCode::Char('y')) {
        Some(Action::RestartAll { sessions }) => assert_eq!(sessions.len(), 2),
        other => panic!("expected both sessions to restart, got {other:?}"),
    }
}

/// User-idled tasks restart like any other Idle session.
#[test]
fn space_e_and_space_shift_e_treat_user_idled_tasks_as_idle() {
    for command in ["npm run dev", "r3 watch review_abc"] {
        let mut d = TestDashboard::new(120, 20);
        let mut task = session(1, "/home/test/proj", SessionStatus::BackgroundActive);
        task.background_commands = vec![command.into()];
        super::tasks::apply_idle_commands(&mut task, &[super::tasks::TaskRule::new(command, true)]);
        d.set_sessions(vec![task]);
        d.press(KeyCode::Char(' '));
        d.press(KeyCode::Char('e'));
        assert!(
            d.app.confirmation.is_some(),
            "{command} should confirm, not refuse"
        );
        assert!(matches!(
            d.press(KeyCode::Char('y')),
            Some(Action::RestartSession(_))
        ));
    }

    // User-idled sessions are also included in restart-all.
    let mut d = TestDashboard::new(120, 20);
    d.set_sessions(vec![
        session(1, "/home/test/a", SessionStatus::Idle),
        session(2, "/home/test/b", SessionStatus::Idle),
        session(3, "/home/test/c", SessionStatus::Idle),
    ]);
    d.press(KeyCode::Char(' '));
    d.press(KeyCode::Char('E'));
    assert!(d.app.confirmation.is_some());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    match d.press(KeyCode::Char('y')) {
        Some(Action::RestartAll { sessions }) => assert_eq!(sessions.len(), 3),
        other => panic!("expected RestartAll over all three, got {other:?}"),
    }
}

#[test]
fn space_shift_e_with_no_sessions_is_a_noop() {
    let mut d = TestDashboard::new(120, 20);
    d.press(KeyCode::Char(' '));
    let action = d.press(KeyCode::Char('E'));
    assert!(action.is_none());
    assert_eq!(d.app.input_mode, InputMode::Normal);
    assert!(d.app.confirmation.is_none());
}

#[test]
fn default_dir_emoji_and_color_is_deterministic() {
    // The whole point of FNV-1a over DefaultHasher: a given path must map to
    // the same (emoji, color) every call, every process, every machine.
    // Otherwise the dir's "look" flips on dashboard restart.
    let p = "/Users/alice/projects/web";
    let first = default_dir_emoji_and_color(p);
    for _ in 0..3 {
        assert_eq!(default_dir_emoji_and_color(p), first);
    }
    // Trailing slashes are normalised — same key.
    assert_eq!(
        default_dir_emoji_and_color(p),
        default_dir_emoji_and_color(&format!("{p}/"))
    );
    // Different paths should reach into the icon and color sets independently
    // (i.e. we read both halves of the hash, not the same low bits twice).
    let a = default_dir_emoji_and_color("/a");
    let b = default_dir_emoji_and_color("/b");
    assert_ne!(
        a, b,
        "distinct paths shouldn't collide on this small sample"
    );
}

#[test]
fn picker_arrow_keys_move_cursor() {
    let mut d = TestDashboard::new(120, 15);
    d.press(KeyCode::Char('O'));
    d.app
        .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "abc".chars() {
        d.press(KeyCode::Char(c));
    }
    d.press(KeyCode::Left);
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 2);
    d.press(KeyCode::Home);
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 0);
    d.press(KeyCode::End);
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 3);
    d.press(KeyCode::Left);
    d.press(KeyCode::Right);
    assert_eq!(d.app.picker.as_ref().unwrap().picker.input.cursor(), 3);
}

// =============================================================================
// Restart: restoring flags onto the new pid
// =============================================================================

#[test]
fn restart_restores_flags_to_new_pid_by_window() {
    let mut d = TestDashboard::new(120, 18);
    // The relaunched session reappears under a brand-new launcher pid but
    // reuses the window id `restart_one` captured at launch time.
    let s = session(7, "/home/test/proj", SessionStatus::Idle);
    let new_wid = s.window_id.clone().unwrap();
    d.set_sessions(vec![s]);
    // The session that died was waiting on a follow-up.
    d.app.pending_flag_restores.insert(
        new_wid,
        super::SessionFlags {
            follow_up: true,
            ..Default::default()
        },
    );

    assert!(d.app.apply_pending_flag_restores());
    let f = d.app.flags_of(&(crate::state::HostId::local(), 7));
    assert!(f.follow_up);
    assert!(!f.pinned);
    // Consumed: a later reload must not re-apply it.
    assert!(d.app.pending_flag_restores.is_empty());
    assert!(!d.app.apply_pending_flag_restores());
}

#[test]
fn restart_restores_pin_with_fresh_seq_above_existing() {
    let mut d = TestDashboard::new(120, 18);
    let live = session(1, "/home/test/a", SessionStatus::Idle);
    let restarted = session(2, "/home/test/b", SessionStatus::Idle);
    let restarted_wid = restarted.window_id.clone().unwrap();
    d.set_sessions(vec![live, restarted]);
    // A live pinned session already holds the lowest seq.
    d.app
        .update_flags((crate::state::HostId::local(), 1), Cursor::HoldIndex, |f| {
            f.pinned = true;
            f.pin_seq = 1;
        });
    d.app.next_pin_seq = 1;
    // Restore a pin onto pid 2 carrying a stale seq from the previous run.
    d.app.pending_flag_restores.insert(
        restarted_wid,
        super::SessionFlags {
            pinned: true,
            pin_seq: 999,
            ..Default::default()
        },
    );

    assert!(d.app.apply_pending_flag_restores());
    let restored = d.app.flags_of(&(crate::state::HostId::local(), 2));
    assert!(restored.pinned);
    // The stale 999 is discarded; a fresh seq is issued above the live pin so
    // the restored session sorts to the top and the counter stays consistent.
    assert_eq!(restored.pin_seq, 2);
    assert!(restored.pin_seq > d.app.flags_of(&(crate::state::HostId::local(), 1)).pin_seq);
    assert_eq!(d.app.next_pin_seq, 2);
}

#[test]
fn restart_restore_waits_until_session_reappears() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    // The replacement window hasn't shown up yet (no session with this id).
    d.app.pending_flag_restores.insert(
        WindowId::from(9999),
        super::SessionFlags {
            follow_up: true,
            ..Default::default()
        },
    );
    assert!(!d.app.apply_pending_flag_restores());
    // Nothing applied, entry retained for a later reload.
    assert!(
        !d.app
            .flags_of(&(crate::state::HostId::local(), 1))
            .follow_up
    );
    assert_eq!(d.app.pending_flag_restores.len(), 1);
}

#[test]
fn snapshot_entry_flags_roundtrip_and_back_compat() {
    use super::{SessionFlags, SessionSnapshotEntry};
    let entry = SessionSnapshotEntry {
        agent: crate::agent::AgentKind::Claude,
        launcher_pid: 1,
        child_pid: 2,
        window_id: WindowId::from(100),
        cwd: "/home/test/proj".to_string(),
        session_id: "sess-1".to_string(),
        flags: SessionFlags {
            pinned: true,
            pin_seq: 3,
            follow_up: false,
        },
    };
    let json = serde_json::to_string(&entry).unwrap();
    let back: SessionSnapshotEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(back.flags, entry.flags);

    // A snapshot written before the flags field existed must still parse, with
    // all-default (no) flags. window_id is here an integer (the pre-abstraction
    // format, before WindowId became a string newtype) — the tolerant
    // deserializer must still accept it, coerced to its decimal string.
    let legacy = r#"{"launcher_pid":1,"child_pid":2,"window_id":100,
        "cwd":"/x","session_id":"s"}"#;
    let parsed: SessionSnapshotEntry = serde_json::from_str(legacy).unwrap();
    assert!(parsed.flags.is_default());
    assert_eq!(parsed.window_id, WindowId::from(100));
}

// =============================================================================
// Override glyphs and the column they reserve
// =============================================================================

#[test]
fn override_glyphs_measure_what_they_paint() {
    // The override indicator's tight two-slot layout rests on every glyph
    // measuring exactly what the terminal paints — the invariant is that
    // agreement, not "emoji only". The secondaries are emoji-presentation, so
    // `unicode-width` says 2 and ratatui parks the glyph in one buffer cell,
    // blanks the cell behind it, and its diff then skips that cell — which is
    // what keeps a neighbouring column's update from clipping the glyph's right
    // half. The follow-up dot is the other legal class: East-Asian-Width `N`, so
    // it measures 1 and paints 1 with no cell behind it to blank. What is
    // *illegal* is a glyph that measures 1 and paints 2 — the Nerd Font PUA
    // glyphs this column used to carry did, and needed a post-render buffer
    // fix-up to fake the agreement. An East-Asian-Width *Ambiguous* dot (`●`,
    // `•`) is the same bug on a terminal configured ambiguous-as-wide.
    use unicode_width::UnicodeWidthStr;
    let pin = "\u{1F4CC}";
    let dot = "\u{2022}";
    // Every secondary, not just the one rendered below: the slot is sized for
    // the class, so a 1-cell replacement would pass the render assertions (the
    // pad simply absorbs it) while breaking measure==paint.
    for (name, glyph) in [
        ("pin", pin),
        ("out-of-sight", "\u{1F648}"),
        ("held-elsewhere", "\u{1F440}"),
    ] {
        assert_eq!(glyph.width(), 2, "{name} secondary must measure two cells");
    }
    assert_eq!(dot.width(), 1, "follow-up dot must measure one cell");
    // ...and `•` is East-Asian-Width Ambiguous, so on a terminal configured
    // ambiguous-as-wide it paints two. That is a chosen tradeoff, documented on
    // `override_indicator_spans`: such a terminal slides a flagged row's status
    // label one column right. Asserted rather than dropped so the exception stays
    // on the record — a swap to a *different* ambiguous glyph trips nothing, but
    // one to an unambiguous glyph (`◉` U+25C9) fails here and sends whoever did it
    // to the note saying that is the fix, not the regression.
    assert_eq!(
        dot.width_cjk(),
        2,
        "known: the follow-up dot is ambiguous-width — see the layout note on \
         `override_indicator_spans` before changing this"
    );
    // The indent is sized for the worst case: both slots occupied at once.
    assert_eq!(
        dot.width() + pin.width(),
        super::format::OVERRIDE_COL_WIDTH as usize,
        "the indent must be exactly wide enough for both slots — narrower \
         silently clips the dot in the cell before the status label"
    );

    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(1, "/home/test/a", SessionStatus::Idle)]);
    d.app
        .update_flags((crate::state::HostId::local(), 1), Cursor::HoldIndex, |f| {
            f.pinned = true;
            f.follow_up = true;
        });
    d.render();

    let buf = d.terminal.backend().buffer();
    let cells_of = |needle: &str| -> Vec<(u16, u16)> {
        (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .filter(|&(x, y)| buf[(x, y)].symbol().contains(needle))
            .collect()
    };
    let pin_hits = cells_of(pin);
    assert_eq!(
        pin_hits.len(),
        1,
        "expected exactly one pin glyph cell, got {pin_hits:?}"
    );
    let (x, y) = pin_hits[0];
    assert_eq!(
        buf[(x, y)].symbol(),
        pin,
        "pin glyph must sit in its cell bare — no padding grapheme appended"
    );
    assert_eq!(
        buf[(x + 1, y)].symbol(),
        " ",
        "the cell the glyph paints over must stay blank"
    );

    // Both slots drew, packed tight and in order: the dot sits in the cell
    // *after* the secondary's two — the one that is blank when nothing is
    // flagged, so the status label's neighbour never moves. A clipped dot, or a
    // dot back on the far side of the emoji, is what this pins.
    let dot_hits = cells_of(dot);
    assert_eq!(
        dot_hits.len(),
        1,
        "expected exactly one follow-up dot cell, got {dot_hits:?}"
    );
    assert_eq!(
        dot_hits[0],
        (x + 2, y),
        "the dot must follow the secondary's slot with no separator"
    );
}

#[test]
fn the_override_indent_is_the_width_the_status_column_reserves() {
    // The indicator has no column of its own — it is the leading spans of the
    // status cell, and `status_width` adds `OVERRIDE_COL_WIDTH` on the promise
    // that those spans come out to exactly that. Nothing in the type system
    // holds the two together, so an added glyph combination that overruns would
    // simply push the status label right on that one row (or clip the last
    // column). Every combination, including the empty one, must measure the
    // same: the label starts at a fixed offset down the whole table.
    use crate::app::format::{Detached, override_indicator_spans};
    use unicode_width::UnicodeWidthStr;

    let secondaries = [None, Some(Detached::Free), Some(Detached::HeldElsewhere)];
    for follow_up in [false, true] {
        for pinned in [false, true] {
            for detached in secondaries {
                let w: usize = override_indicator_spans(follow_up, pinned, detached)
                    .iter()
                    .map(|s| s.content.width())
                    .sum();
                assert_eq!(
                    w,
                    super::format::OVERRIDE_COL_WIDTH as usize,
                    "follow_up={follow_up} pinned={pinned} detached={detached:?} \
                     measured {w} cells"
                );
            }
        }
    }
}

// =============================================================================
// Copying to the clipboard
// =============================================================================

#[test]
fn y_copies_selected_session_id() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(7, "/home/test/a", SessionStatus::Idle)]);
    d.app.table_state.select(Some(0));
    match d.press(KeyCode::Char('y')) {
        Some(Action::CopySessionId(sid)) => assert_eq!(sid, "sess-7"),
        other => panic!("expected CopySessionId, got {other:?}"),
    }
}

#[test]
fn y_without_session_id_reports_instead_of_copying() {
    let mut d = TestDashboard::new(120, 18);
    let mut s = session(7, "/home/test/a", SessionStatus::Idle);
    s.session_id = None;
    s.child_pid = None;
    d.set_sessions(vec![s]);
    d.app.table_state.select(Some(0));
    assert!(
        d.press(KeyCode::Char('y')).is_none(),
        "no id → no copy action"
    );
    assert!(d.app.status_is_error, "should surface an error status");
}

// =============================================================================
// Work tabs
// =============================================================================

#[test]
fn w_dispatches_work_tab_action_and_map_validates_against_snapshot() {
    let mut d = TestDashboard::new(120, 18);
    d.set_sessions(vec![session(7, "/home/test/a", SessionStatus::Idle)]);
    d.app.table_state.select(Some(0));

    // `w` produces the work-tab action for the selected session's (host, cwd).
    match d.press(KeyCode::Char('w')) {
        Some(Action::OpenShellTab { host, cwd }) => {
            assert!(host.is_local());
            assert_eq!(cwd, "/home/test/a");
        }
        other => panic!("expected OpenShellTab, got {other:?}"),
    }

    // The map returns a recorded tab only while it exists in the snapshot,
    // and prunes the entry once the tab is gone.
    let key = (crate::state::HostId::local(), "/home/test/a".to_string());
    d.app.work_tabs.insert(
        key.clone(),
        super::WorkTab {
            tab_id: TabId::from(3),
            window_id: Some(WindowId::from(9)),
        },
    );
    let live = vec![crate::terminal::Tab {
        id: TabId::from(3),
        title: "a".into(),
        is_focused: false,
        windows: vec![WindowId::from(9)],
    }];
    assert_eq!(d.app.live_work_tab(&key, &live), Some(TabId::from(3)));

    // zellij recycles a closed highest tab's id, so an id match with the wrong
    // title (an unrelated tab inherited the number) must not count as live.
    let recycled = vec![crate::terminal::Tab {
        id: TabId::from(3),
        title: "something-else".into(),
        is_focused: false,
        windows: vec![WindowId::from(9)],
    }];
    assert_eq!(
        d.app.live_work_tab(&key, &recycled),
        None,
        "recycled id with a different title → no reuse"
    );

    d.app.work_tabs.insert(
        key.clone(),
        super::WorkTab {
            tab_id: TabId::from(3),
            window_id: Some(WindowId::from(9)),
        },
    );
    assert_eq!(
        d.app.live_work_tab(&key, &[]),
        None,
        "closed tab → no reuse"
    );
    assert!(
        !d.app.work_tabs.contains_key(&key),
        "stale entry should be pruned"
    );
}

#[test]
fn live_work_tab_validates_recorded_window_in_tab() {
    let mut d = TestDashboard::new(120, 18);
    let key = (crate::state::HostId::local(), "/home/test/a".to_string());

    // A recorded window that's still inside the (id, title)-matching tab proves
    // it's the same tab captain-miao spawned — accepted (zellij pane ids never
    // recycle, so this can't be an impostor).
    d.app.work_tabs.insert(
        key.clone(),
        super::WorkTab {
            tab_id: TabId::from(5),
            window_id: Some(WindowId::from(42)),
        },
    );
    let live = vec![crate::terminal::Tab {
        id: TabId::from(5),
        title: "a".into(),
        is_focused: false,
        windows: vec![WindowId::from(7), WindowId::from(42)],
    }];
    assert_eq!(d.app.live_work_tab(&key, &live), Some(TabId::from(5)));

    // Same id + title but the recorded window is gone → a recycled tab id wearing
    // the same basename (an impostor). Reject and prune.
    d.app.work_tabs.insert(
        key.clone(),
        super::WorkTab {
            tab_id: TabId::from(5),
            window_id: Some(WindowId::from(42)),
        },
    );
    let impostor = vec![crate::terminal::Tab {
        id: TabId::from(5),
        title: "a".into(),
        is_focused: false,
        windows: vec![WindowId::from(7)],
    }];
    assert_eq!(
        d.app.live_work_tab(&key, &impostor),
        None,
        "recycled id, matching title, but recorded window absent → no reuse"
    );
    assert!(
        !d.app.work_tabs.contains_key(&key),
        "impostor entry should be pruned"
    );

    // A legacy entry (no window id, from a pre-window-id work-tabs.json) falls
    // back to (id, title) validation and is accepted without a window check.
    d.app.work_tabs.insert(
        key.clone(),
        super::WorkTab {
            tab_id: TabId::from(5),
            window_id: None,
        },
    );
    let no_matching_window = vec![crate::terminal::Tab {
        id: TabId::from(5),
        title: "a".into(),
        is_focused: false,
        windows: vec![WindowId::from(7)],
    }];
    assert_eq!(
        d.app.live_work_tab(&key, &no_matching_window),
        Some(TabId::from(5)),
        "legacy entry (window_id None) → id + title acceptance"
    );
}

#[test]
fn work_tab_title_names_the_host_for_a_remote_tab() {
    let mut d = TestDashboard::new(120, 18);
    let box_host = crate::state::HostId("box".into());
    d.app.host_icons.insert(box_host.clone(), "🚀".into());
    // This machine's work tabs stay bare — the host adds nothing.
    assert_eq!(
        d.app
            .work_tab_title(&crate::state::HostId::local(), "/home/test/proj"),
        "proj"
    );
    // A remote tab is an ssh session whose own `[hostname]` title can only ever
    // reach the *window* title, never the tab label (the spawn sets an explicit
    // tab title, which overrides the follow-the-window default on both
    // backends). So the host rides in the title we stamp — as its icon, which
    // costs the basename two cells instead of the label's six, bracketed so the
    // glyph doesn't run into the basename.
    assert_eq!(d.app.work_tab_title(&box_host, "~/proj"), "[🚀] proj");
    // An unconfigured host still gets a glyph, so the prefix is never empty.
    let unconfigured = d
        .app
        .work_tab_title(&crate::state::HostId("other".into()), "~/proj");
    assert!(
        unconfigured.ends_with("] proj") && !unconfigured.starts_with("[]"),
        "a host with no configured icon falls back to a deterministic one: {unconfigured}"
    );

    // …and the spawn and the validation must agree on it, or every remote `w`
    // prunes its own entry and spawns a duplicate tab. `live_work_tab` derives
    // the expected title from the same key, so a tab wearing the prefixed title
    // validates and a bare-basename one (a pre-prefix `work-tabs.json` entry)
    // does not.
    let key = (box_host, "~/proj".to_string());
    let entry = super::WorkTab {
        tab_id: TabId::from(4),
        window_id: Some(WindowId::from(8)),
    };
    d.app.work_tabs.insert(key.clone(), entry.clone());
    let live = vec![crate::terminal::Tab {
        id: TabId::from(4),
        title: "[🚀] proj".into(),
        is_focused: false,
        windows: vec![WindowId::from(8)],
    }];
    assert_eq!(d.app.live_work_tab(&key, &live), Some(TabId::from(4)));

    d.app.work_tabs.insert(key.clone(), entry.clone());
    let legacy = vec![crate::terminal::Tab {
        id: TabId::from(4),
        title: "proj".into(),
        is_focused: false,
        windows: vec![WindowId::from(8)],
    }];
    assert_eq!(
        d.app.live_work_tab(&key, &legacy),
        None,
        "a pre-prefix entry fails the title check and self-heals into a fresh spawn"
    );

    // Re-iconing the host takes the same self-healing path: the open tab no
    // longer wears the title the key now derives, so it is pruned rather than
    // reused under a stale glyph.
    d.app.work_tabs.insert(key.clone(), entry);
    d.app.host_icons.insert(key.0.clone(), "🐧".into());
    assert_eq!(
        d.app.live_work_tab(&key, &live),
        None,
        "a tab wearing the previous icon fails the title check"
    );
}

#[test]
fn work_tabs_persist_across_restart() {
    // The work-tab map must survive a dashboard restart: the terminal keeps the
    // tabs alive, so `w` should return to them instead of spawning duplicates.
    let mut d = TestDashboard::new(120, 18);
    // Production creates the state dir at startup (write_dashboard_pid_and_window);
    // tests must do so before the first state-file write.
    let _ = std::fs::create_dir_all(crate::state::state_dir());
    let key = (crate::state::HostId::local(), "/home/test/a".to_string());
    d.app.work_tabs.insert(
        key.clone(),
        super::WorkTab {
            tab_id: TabId::from(7),
            window_id: Some(WindowId::from(11)),
        },
    );
    d.app.save_work_tabs();

    // A fresh App (simulating a restart) starts empty, then re-seeds from disk.
    let mut restarted = App::new();
    assert!(
        restarted.work_tabs.is_empty(),
        "a fresh App has no work tabs"
    );
    restarted.load_work_tabs();
    let seeded = restarted.work_tabs.get(&key).expect("re-seeded from disk");
    assert_eq!(seeded.tab_id, TabId::from(7));
    assert_eq!(
        seeded.window_id,
        Some(WindowId::from(11)),
        "the recorded window id should round-trip through work-tabs.json"
    );

    // The `w` handler persists after `live_work_tab` prunes a dead entry, so the
    // pruned map doesn't resurrect it on the next restart. Simulate that here:
    // prune in-memory, then save (as the handler does).
    restarted.live_work_tab(&key, &[]);
    assert!(
        !restarted.work_tabs.contains_key(&key),
        "live_work_tab prunes the stale entry in memory"
    );
    restarted.save_work_tabs();
    let mut again = App::new();
    again.load_work_tabs();
    assert!(
        !again.work_tabs.contains_key(&key),
        "a pruned-then-saved entry should not survive to the next restart"
    );
}

// =============================================================================
// Spawn target and sessions layout
// =============================================================================

#[test]
fn launch_tab_title_expands_template() {
    use super::run::expand_tab_title;
    use crate::agent::AgentKind;

    // The default template names the session's project and backend.
    assert_eq!(
        expand_tab_title("{agent}: {basename}", AgentKind::Claude, "/home/test/r3"),
        "Claude: r3"
    );
    assert_eq!(
        expand_tab_title("{agent}: {basename}", AgentKind::Codex, "/home/test/r3"),
        "Codex: r3"
    );
    // {cwd} carries the full path; a pathless cwd falls back to itself.
    assert_eq!(
        expand_tab_title("[{cwd}]", AgentKind::Claude, "/a/b"),
        "[/a/b]"
    );
    assert_eq!(expand_tab_title("{basename}", AgentKind::Claude, "/"), "/");
    // A literal title (no placeholders) passes through untouched.
    assert_eq!(
        expand_tab_title("Claude (new)", AgentKind::Claude, "/x"),
        "Claude (new)"
    );
}

#[test]
fn spawn_target_respects_capabilities_and_layout() {
    use super::run::resolve_spawn_target;
    use crate::terminal::{Capabilities, SessionsLayout, SpawnTarget};

    let kitty = Capabilities::default();
    // The backends' real values, not hand-built literals, so a future
    // capability field can't silently diverge from what a backend reports.
    let zellij = crate::terminal::zellij::CAPABILITIES;
    // tmux: neither stacks nor floats — the one backend that exercises the
    // Stacked fallback arm below (it was dead code before tmux existed).
    let bare = crate::terminal::tmux::CAPABILITIES;
    assert!(!bare.window_stacking && !bare.floating_sessions);

    // Per-tab: a fresh tab per session on every backend.
    for caps in [kitty, zellij, bare] {
        assert!(matches!(
            resolve_spawn_target(caps, SessionsLayout::PerTab),
            SpawnTarget::NewTab
        ));
    }

    // Stacked: a window-stacking backend (kitty) uses the shared `miao:sessions`
    // stack tab.
    assert!(matches!(
        resolve_spawn_target(kitty, SessionsLayout::Stacked),
        SpawnTarget::SharedStackTab
    ));
    // Stacked: a floating-sessions backend (zellij) floats every session in the
    // shared sessions tab.
    assert!(matches!(
        resolve_spawn_target(zellij, SessionsLayout::Stacked),
        SpawnTarget::Floating
    ));
    // Stacked: a backend that neither stacks nor floats (tmux) → a tab per
    // session, i.e. the same answer as Per-tab.
    assert!(matches!(
        resolve_spawn_target(bare, SessionsLayout::Stacked),
        SpawnTarget::NewTab
    ));

    // …which is exactly why the layout toggle is not offered there: both
    // layouts resolve to the same target, so the toggle would only flip a
    // persisted label. The
    // key, its `?`-help entry and the header indicator all hang off this.
    assert!(!bare.layout_is_a_choice());
    assert!(kitty.layout_is_a_choice());
    assert!(zellij.layout_is_a_choice());
}

#[test]
fn sessions_layout_label_round_trips() {
    use crate::terminal::SessionsLayout;
    // The persistence contract dashboard-overrides.json relies on: label() is
    // what's written, from_label() reads it back, and an unknown value falls
    // through to None (so the default is kept).
    for l in [SessionsLayout::Stacked, SessionsLayout::PerTab] {
        assert_eq!(SessionsLayout::from_label(l.label()), Some(l));
        assert_eq!(l.toggled().toggled(), l);
        assert_ne!(l.toggled(), l);
    }
    assert_eq!(SessionsLayout::from_label("bogus"), None);
    assert_eq!(SessionsLayout::default(), SessionsLayout::Stacked);
}

// =============================================================================
// Host reconciliation, and the clipboard server
// =============================================================================

#[test]
fn host_panel_reconnect_requests_a_fresh_ssh_connection() {
    const CHILD: &str = "CM_TEST_HOST_RECONNECT";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::host_panel_reconnect_requests_a_fresh_ssh_connection",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_RUNTIME_DIR", dir.path().join("run"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // Enter the runtime without driving it: this tests the key's intent,
    // independently of SSH subprocess speed or any real host.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let mut d = TestDashboard::new(100, 30);
    d.app.open_host_edit_from(vec![super::hosts::HostConfig {
        label: "reconnect-test".into(),
        ssh: Some("example.invalid".into()),
        ..Default::default()
    }]);
    d.app.host_edit.as_mut().unwrap().cursor = 1;
    d.press(KeyCode::Char('c'));
    assert!(d.app.host_edit.as_ref().unwrap().rows[1].disabled);
    d.press(KeyCode::Char('c'));
    assert!(!d.app.host_edit.as_ref().unwrap().rows[1].disabled);
    let backend = d
        .app
        .backend_for(&crate::state::HostId("reconnect-test".into()))
        .unwrap();
    assert!(
        backend
            .conn_log()
            .iter()
            .any(|entry| entry.text.contains("fresh SSH connection requested")),
        "c twice must replace the SSH master, not just the dashboard backend"
    );
}

/// Committing a hosts-panel row used to rebuild every backend, so changing one
/// host's target dropped and re-dialled every *other* host too — and an emoji
/// edit did the same. What a backend is built from is the label and the
/// transport, so a cosmetic edit carries every connection across untouched.
#[test]
fn only_a_changed_connection_string_reconnects() {
    use super::hosts::HostConfig;
    use crate::state::HostId;
    use std::collections::HashSet;
    let host = |label: &str, ssh: &str, icon: &str| HostConfig {
        label: label.into(),
        ssh: Some(ssh.into()),
        socket: None,
        icon: Some(icon.into()),
        disabled: false,
        options: Vec::new(),
        forwards: Vec::new(),
        clipboard: false,
        tower: false,
        shell_command: None,
    };
    let none = HashSet::new();
    let ids = |hosts: &[HostConfig]| App::dialled_identities(hosts, &none);
    let before = vec![host("box", "user@box", "🖥")];

    // Icon-only: identical identities, so nothing re-dials.
    assert_eq!(ids(&before), ids(&[host("box", "user@box", "🛰")]));
    // Target, label, and transport kind each move it.
    assert_ne!(ids(&before), ids(&[host("box", "user@other", "🖥")]));
    assert_ne!(ids(&before), ids(&[host("box2", "user@box", "🖥")]));
    assert_ne!(
        ids(&before),
        ids(&[HostConfig {
            label: "box".into(),
            ssh: None,
            socket: Some("/run/x.sock".into()),
            icon: Some("🖥".into()),
            disabled: false,
            options: Vec::new(),
            forwards: Vec::new(),
            clipboard: false,
            tower: false,
            shell_command: None,
        }])
    );
    // A port forward is part of the ssh child's argv, so changing the set has to
    // re-dial — nothing else re-runs `setup_ssh`, and a forward that only took
    // effect after the next unrelated reconnect would read as the field simply
    // not working.
    assert_ne!(
        ids(&before),
        ids(&[HostConfig {
            options: vec!["-C".into()],
            ..host("box", "user@box", "🖥")
        }])
    );
    // And so does the clipboard toggle: it is one more `-R` on the tunnel child.
    // Turning it *off* is the direction that matters — a forward that lingered
    // until the next unrelated reconnect would leave the host reading a
    // clipboard the user had just revoked.
    assert_ne!(
        ids(&before),
        ids(&[HostConfig {
            clipboard: true,
            ..host("box", "user@box", "🖥")
        }])
    );
    // A suspended host is absent rather than present-and-off, which is what
    // makes `c` drop the connection and pressing it again dial a fresh one.
    assert!(
        ids(&[HostConfig {
            disabled: true,
            ..host("box", "user@box", "🖥")
        }])
        .is_empty()
    );
    // As is a host held down for an upgrade, and one with no target typed yet.
    assert!(App::dialled_identities(&before, &HashSet::from([HostId("box".into())])).is_empty());
    assert!(
        ids(&[HostConfig {
            ssh: None,
            ..host("box", "", "🖥")
        }])
        .is_empty()
    );
    // A host aliasing the reserved local id never gets a backend — its sessions
    // would be misclassified as local everywhere `(host, pid)` keying relies on
    // `is_local()`.
    assert!(ids(&[host("local", "user@box", "🖥")]).is_empty());
}

/// The reconcile is per host: an edit to one leaves every other connection —
/// and so every other host's rows — exactly where it was. Before this, changing
/// one host re-dialled all of them, so the table blanked every remote row and
/// claimed to be loading from every box.
#[test]
fn reconciling_hosts_touches_only_the_hosts_that_changed() {
    use super::hosts::HostConfig;
    use std::collections::HashSet;
    let host = |label: &str, ssh: &str| HostConfig {
        label: label.into(),
        ssh: Some(ssh.into()),
        socket: None,
        icon: None,
        disabled: false,
        options: Vec::new(),
        forwards: Vec::new(),
        clipboard: false,
        tower: false,
        shell_command: None,
    };
    let none = HashSet::new();
    let live = App::dialled_identities(&[host("a", "user@a"), host("b", "user@b")], &none);

    // Nothing changed: every wanted host claims the backend it already has.
    assert_eq!(App::plan_reconcile(&live, &live), vec![Some(0), Some(1)]);
    // `b` re-targeted: `a` is carried across, `b` is dialled anew, and the old
    // `b` (index 1, claimed by nobody) is dropped.
    let retargeted = App::dialled_identities(&[host("a", "user@a"), host("b", "user@b2")], &none);
    assert_eq!(App::plan_reconcile(&live, &retargeted), vec![Some(0), None]);
    // A host added in the middle shifts nothing: the plan is by identity, not by
    // position, so `b` keeps its connection even though its index moved.
    let inserted = App::dialled_identities(
        &[
            host("a", "user@a"),
            host("c", "user@c"),
            host("b", "user@b"),
        ],
        &none,
    );
    assert_eq!(
        App::plan_reconcile(&live, &inserted),
        vec![Some(0), None, Some(1)]
    );
    // Removing the first host leaves the second alone.
    let removed = App::dialled_identities(&[host("b", "user@b")], &none);
    assert_eq!(App::plan_reconcile(&live, &removed), vec![Some(1)]);
    // Two rows that dial the same thing get one connection each, never the same
    // one twice — the second is a fresh dial.
    let twins = App::dialled_identities(&[host("a", "user@a"), host("a", "user@a")], &none);
    assert_eq!(App::plan_reconcile(&live, &twins), vec![Some(0), None]);
}

/// The clipboard server runs only while some host is actually offered the
/// clipboard, so a user who never enables it never pays for a second process.
#[test]
fn the_clipboard_server_runs_only_when_a_host_wants_it() {
    use super::hosts::HostConfig;
    let host = |clipboard: bool, disabled: bool, socket: Option<&str>| HostConfig {
        label: "box".into(),
        ssh: socket.is_none().then(|| "user@box".to_string()),
        socket: socket.map(str::to_string),
        icon: None,
        disabled,
        options: Vec::new(),
        forwards: Vec::new(),
        clipboard,
        tower: false,
        shell_command: None,
    };
    assert!(!App::any_host_wants_clipboard(&[]));
    assert!(!App::any_host_wants_clipboard(&[host(false, false, None)]));
    assert!(App::any_host_wants_clipboard(&[host(true, false, None)]));
    // A suspended host is not connected, so nothing there can ask.
    assert!(!App::any_host_wants_clipboard(&[host(true, true, None)]));
    // A socket host counts: pooled-localhost needs no forward, because the
    // socket is already on that machine — but it does need the server running
    // for the shim to find.
    assert!(App::any_host_wants_clipboard(&[host(
        true,
        false,
        Some("/run/x.sock")
    )]));
    // One host asking is enough.
    assert!(App::any_host_wants_clipboard(&[
        host(false, false, None),
        host(true, false, None)
    ]));
}

// =============================================================================
// Pruning writes the bindings file
// =============================================================================

/// A prune must reach `window-bindings.json`, not just the in-memory map.
///
/// The timer prune exists precisely for the case where **no reload runs** —
/// closing an attach window moves no state file and produces no host delta — and
/// `reload_sessions` is the file's only other writer. Left unpersisted, the file
/// keeps naming a dead window for the external `focus` bell to resolve against,
/// and the next startup re-seeds the stale binding.
#[test]
fn pruning_a_dead_window_rewrites_the_bindings_file() {
    let _guard = bindings_file_guard();
    use crate::state::{HostId, WindowBinding};
    use crate::terminal::WindowId;

    let mut d = TestDashboard::new(120, 10);
    let _ = std::fs::create_dir_all(crate::state::state_dir());
    d.app.terminal_identity = Some("kitty:me".into());

    // A pooled remote row with a live attach window, recorded and persisted the
    // way an attach does it.
    let mut s = session(1, "/srv/proj", SessionStatus::Idle);
    s.host = HostId("box".into());
    s.pool_session = Some("cm-claude-1".into());
    d.set_sessions(vec![s]);
    d.app.record_window_binding(
        HostId("box".into()),
        "cm-claude-1".into(),
        WindowId::from(300u64),
        "attempt",
    );
    d.app.write_window_bindings_file();
    let on_disk: Vec<WindowBinding> =
        crate::state::read_json(&crate::state::window_bindings_path()).unwrap_or_default();
    assert!(
        on_disk.iter().any(|b| b.token == "cm-claude-1"),
        "precondition: the binding should be on disk: {on_disk:?}"
    );

    // The window is gone from the terminal: prune, and the file must follow.
    assert!(super::run::prune_detached_from_tabs(&mut d.app, &[]));
    assert!(
        d.app
            .window_bindings
            .window_for(&HostId("box".into()), "cm-claude-1")
            .is_none()
    );
    let on_disk: Vec<WindowBinding> =
        crate::state::read_json(&crate::state::window_bindings_path()).unwrap_or_default();
    assert!(
        !on_disk.iter().any(|b| b.token == "cm-claude-1"),
        "the dropped binding is still on disk: {on_disk:?}"
    );
}

// =============================================================================
// Logo graphics
// =============================================================================

#[test]
fn paw_clicks_summon_kittens_only_with_graphics_and_throttle_bursts() {
    use ratatui::layout::Rect;

    let mut d = TestDashboard::new(80, 24);
    d.app.logo.caps = None;
    d.render();
    let paw = d.app.logo.rect.unwrap();
    d.click(paw.x, paw.y);
    assert!(!d.app.cat_walking());

    d.app.logo.caps = Some(crate::terminal::graphics::CellSize { w: 8, h: 16 });
    d.render();
    d.click(paw.x, paw.y);
    d.click(paw.x + 1, paw.y);
    assert_eq!(d.app.logo.cats.len(), 1);
    assert!(d.app.logo.pulse_pending);
    assert_eq!(
        d.app.logo.cat_track.unwrap(),
        Rect::new(0, paw.y + 1, 80, 1)
    );
    d.app.logo.pulse_pending = false;
    for _ in 0..20 {
        d.click(paw.x, paw.y);
    }
    assert_eq!(d.app.logo.cats.len(), 1);
    assert!(d.app.logo.pulse_pending);
}

#[test]
fn kitten_cooldown_ignores_extra_clicks_and_survives_resize_and_departure() {
    use std::time::{Duration, Instant};

    let mut d = TestDashboard::new(80, 24);
    d.app.logo.caps = Some(crate::terminal::graphics::CellSize { w: 8, h: 16 });
    let start = Instant::now();
    d.app.start_logo_anim(start);
    assert_eq!(d.app.logo.cats.len(), 1);

    d.app.invalidate_logo_graphics();
    d.app.logo.pulse_pending = false;
    d.app.start_logo_anim(start + Duration::from_millis(999));
    assert_eq!(d.app.logo.cats.len(), 1);
    assert!(d.app.logo.pulse_pending);
    d.app.start_logo_anim(start + Duration::from_secs(1));
    assert_eq!(d.app.logo.cats.len(), 2);

    // An empty lane must not allow rapid summons after a resize or departure.
    d.app.logo.cats.clear();
    d.app.start_logo_anim(start + Duration::from_millis(1500));
    assert!(!d.app.cat_walking());
    d.app.start_logo_anim(start + Duration::from_secs(2));
    assert_eq!(d.app.logo.cats.len(), 1);
}

#[test]
fn kitten_pool_stays_capped_and_full_pool_clicks_do_not_start_a_cooldown() {
    use std::time::{Duration, Instant};

    let mut d = TestDashboard::new(80, 24);
    d.app.logo.caps = Some(crate::terminal::graphics::CellSize { w: 8, h: 16 });
    let start = Instant::now();
    for i in 0..12 {
        d.app.start_logo_anim(start + Duration::from_secs(i));
    }
    assert_eq!(d.app.logo.cats.len(), 12);
    d.app.logo.pulse_pending = false;
    let next = start + Duration::from_secs(12);
    d.app.start_logo_anim(next);
    assert_eq!(d.app.logo.cats.len(), 12);
    assert!(d.app.logo.pulse_pending);

    d.app.logo.cats.pop();
    d.app.start_logo_anim(next);
    assert_eq!(d.app.logo.cats.len(), 12);
}

/// A resize costs the logo its kitty *images*, not just its placement: ratatui
/// clears the screen on every resize, and kitty's clear frees every image the
/// deleted placements leave unreferenced — all three paws, since only the shown
/// colour is ever placed. So the invalidation must force a re-upload; marking
/// only the placement stale would re-place a freed id, which fails silently
/// under `q=2` and leaves the paw blank for the rest of the run.
#[test]
fn resize_invalidation_forces_a_logo_re_upload() {
    let mut d = TestDashboard::new(80, 24);
    d.app.logo.caps = Some(crate::terminal::graphics::CellSize { w: 8, h: 16 });
    d.app.logo.composed = true;
    d.app.logo.placed_color = Some(super::logo::PawState::Idle);
    // A cat mid-walk, its sheet already uploaded.
    d.app.start_logo_anim(std::time::Instant::now());
    assert!(d.app.cat_walking(), "precondition: a cat should be walking");

    d.app.invalidate_logo_graphics();

    assert!(
        !d.app.logo.composed,
        "the paws must be re-uploaded, not merely re-placed"
    );
    assert!(d.app.logo.placed_color.is_none());
    // The walk isn't retired — the cat re-transmits its sheet on the next frame
    // rather than finishing its trip invisibly.
    assert!(d.app.cat_walking());
}

// =============================================================================
// The backend cycle (Ctrl-t)
// =============================================================================

/// Step through the enabled preference order and wrap, skipping disabled agents.
#[test]
fn the_backend_cycle_walks_only_what_is_enabled() {
    use super::keys::cycle_agent;
    use crate::agent::AgentKind::{Claude, Codex, Reasonix};

    let enabled = [Claude, Reasonix];
    assert_eq!(cycle_agent(Claude, &enabled), Reasonix);
    // Wraps rather than stopping at the end.
    assert_eq!(cycle_agent(Reasonix, &enabled), Claude);
    // A single enabled backend is a no-op, not a panic on `% 1`.
    assert_eq!(cycle_agent(Claude, &[Claude]), Claude);
    // Codex is disabled here, so the cycle never offers it.
    assert!(!enabled.contains(&Codex));
}

/// A default outside the enabled list and an empty list both stay well-defined.
#[test]
fn the_backend_cycle_handles_a_default_outside_the_enabled_list() {
    use super::keys::cycle_agent;
    use crate::agent::AgentKind::{Claude, Codex, Reasonix};

    // The first press must reach the first stop, not skip past it.
    assert_eq!(cycle_agent(Codex, &[Claude, Reasonix]), Claude);

    // Never offer a disabled agent as a fallback.
    assert_eq!(
        cycle_agent(Claude, &[]),
        Claude,
        "an empty enabled set must leave the current agent unchanged"
    );
}

#[test]
fn detail_explains_disconnection_and_advertises_the_remapped_full_id_copy() {
    use crate::agent::AgentKind;
    use crate::config::KeyBinding;
    let mut d = TestDashboard::new(160, 30);
    d.app.detail_visible = true;
    d.app.detail_width = 75;
    let id = "12345678-abcd-4321-abcd-123456789abc";
    let mut row = session(543, "~/project", SessionStatus::Starting);
    row.agent = AgentKind::Codex;
    row.session_id = Some(id.into());
    row.codex_mode = cm_core::agents::codex::CodexMode::AppServer;
    row.codex_connected = Some(false);
    row.codex_control = true;
    row.child_pid = Some(544);
    d.set_sessions(vec![row]);
    d.app.keymap = super::keymap::Keymap::from_config(&std::collections::HashMap::from([(
        "copy_id".into(),
        KeyBinding::One("Y".into()),
    )]))
    .0;
    let rendered = d.render();
    assert!(
        rendered.contains("Codex app-server disconnected"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Reconnect in the Codex terminal"),
        "{rendered}"
    );
    assert!(rendered.contains(id), "{rendered}");
    assert!(rendered.contains("Y: copy full ID"), "{rendered}");
    assert!(
        matches!(d.press(KeyCode::Char('Y')), Some(Action::CopySessionId(copied)) if copied == id)
    );
}

#[test]
fn narrow_detail_prioritizes_cleanup_failure_and_retry() {
    let mut d = TestDashboard::new(78, 28);
    d.app.detail_visible = true;
    let mut row = session(543, "~/project", SessionStatus::Idle);
    row.cleanup = Some(crate::state::CleanupStatus::Failed {
        message: "Background cleanup refused".into(),
    });
    d.set_sessions(vec![row]);
    let rendered = d.render();
    assert!(rendered.contains("retry Close session"), "{rendered}");
    assert!(
        rendered.contains("Background cleanup refused"),
        "{rendered}"
    );
}

#[test]
fn forced_removal_keeps_the_row_hidden_and_reports_execution_uncertainty() {
    use super::{KillOrigin, KillResult};
    use crate::backend::{Backend, ForcedRemoval, KillOutcome, RemoteBackend};
    use crate::state::HostId;
    for (reason, expected) in [
        (
            ForcedRemoval::AppServerUnreachable,
            "Server-side work may still be running",
        ),
        (ForcedRemoval::ThreadMissing, "thread was not found"),
        (ForcedRemoval::Unknown, "cleanup was not confirmed"),
    ] {
        let mut d = TestDashboard::new(120, 20);
        let host = HostId("test-host".into());
        let mut row = session(321, "~/project", SessionStatus::Starting);
        row.host = host.clone();
        let key = row.key();
        let remote = RemoteBackend::unconnected_for_tests(host.clone(), vec![row]);
        d.app.backends.push(Backend::Remote(remote));
        d.app.backends.last().unwrap().presume_killed(&key);
        super::run::apply_kill_result(
            &mut d.app,
            KillResult {
                host,
                key,
                outcome: KillOutcome::Forced(reason),
                origin: KillOrigin::Asked,
                window: None,
            },
        );
        assert!(
            d.app
                .backends
                .last_mut()
                .unwrap()
                .list_sessions()
                .is_empty()
        );
        assert!(d.app.status_msg.as_deref().unwrap().contains(expected));
        assert!(
            !d.app
                .status_msg
                .as_deref()
                .unwrap()
                .contains("Session terminated")
        );
        assert_eq!(
            d.app.status_is_error,
            reason != ForcedRemoval::ThreadMissing
        );
    }
}

#[test]
fn rejected_cleanup_restores_the_optimistic_row_and_keeps_its_window_binding() {
    use super::{KillOrigin, KillResult, KillWindow};
    use crate::backend::{Backend, KillOutcome, RemoteBackend};
    use crate::state::HostId;
    let mut d = TestDashboard::new(120, 20);
    let host = HostId("test-host".into());
    let mut row = session(321, "~/work", SessionStatus::Active);
    row.host = host.clone();
    row.pool_session = Some("test-pool".into());
    let key = row.key();
    let window = WindowId::from(1234);
    let remote = RemoteBackend::unconnected_for_tests(host.clone(), vec![row.clone()]);
    d.app.backends.push(Backend::Remote(remote));
    d.app
        .record_window_binding(host.clone(), "test-pool".into(), window.clone(), "attempt");
    d.app.backends.last().unwrap().presume_killed(&key);
    assert!(
        d.app
            .backends
            .last_mut()
            .unwrap()
            .list_sessions()
            .is_empty()
    );
    super::run::apply_kill_result(
        &mut d.app,
        KillResult {
            host: host.clone(),
            key,
            outcome: KillOutcome::Failed("Codex cleanup refused".into()),
            origin: KillOrigin::Asked,
            window: Some(KillWindow {
                id: window.clone(),
                pid: None,
                binding_token: Some("test-pool".into()),
                attach_id: Some("attempt".into()),
            }),
        },
    );
    assert_eq!(d.app.backends.last_mut().unwrap().list_sessions().len(), 1);
    assert_eq!(d.app.window_id_for_session(&row), Some(window));
    assert!(d.app.status_is_error);
    assert!(
        d.app
            .status_msg
            .as_deref()
            .unwrap()
            .contains("Codex cleanup refused")
    );
}

#[test]
fn escape_cancels_prefixes_and_clears_search_before_dismissing_notifications() {
    let mut d = TestDashboard::new(100, 24);
    d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
    d.app.set_status("Older notification".into(), true);
    d.app.set_status("Newest notification".into(), true);
    assert!(!d.render().contains("dismiss oldest"));
    d.app.set_search_filter(Some("project".into()));
    let out = d.render();
    assert!(!out.contains("dismiss oldest"), "{out}");

    for prefix in [' ', 'g'] {
        d.press(KeyCode::Char(prefix));
        assert!(!d.render().contains("dismiss oldest"));
        assert!(d.press(KeyCode::Esc).is_none());
        assert!(!d.app.pending_g);
        assert!(d.app.pending_prefix.is_empty());
        assert_eq!(d.app.search_filter.as_deref(), Some("project"));
        assert!(d.render().contains("Newest notification"));
    }
    assert!(d.press(KeyCode::Esc).is_none());
    assert!(d.app.search_filter.is_none());
    let out = d.render();
    assert!(out.contains("Newest notification"), "{out}");
    assert!(out.contains("Older notification"), "{out}");
    assert!(!out.contains("dismiss oldest"), "{out}");

    assert!(d.press(KeyCode::Esc).is_none());
    let out = d.render();
    assert!(!out.contains("Older notification"), "{out}");
    assert!(out.contains("Newest notification"), "{out}");
    assert!(d.press(KeyCode::Esc).is_none());
    assert!(!d.render().contains("Newest notification"));
    assert!(d.press(KeyCode::Esc).is_none());
    assert!(matches!(
        d.press(KeyCode::Char('X')),
        Some(Action::KillSession { .. })
    ));
}

#[test]
fn escape_closes_panels_or_search_input_before_dismissing_notifications() {
    for sequence in ["?", " m", " ts", ",", "/"] {
        let mut d = TestDashboard::new(100, 24);
        d.set_sessions(vec![session(1, "/tmp/project", SessionStatus::Idle)]);
        d.app.set_status("Persistent notification".into(), true);
        for key in sequence.chars() {
            d.press(KeyCode::Char(key));
        }
        assert!(
            d.app.input_mode != InputMode::Normal || d.app.session_detail,
            "{sequence}"
        );
        assert!(d.press(KeyCode::Esc).is_none());
        assert_eq!(d.app.input_mode, InputMode::Normal, "{sequence}");
        assert!(!d.app.session_detail, "{sequence}");
        assert!(d.render().contains("Persistent notification"), "{sequence}");
        assert!(d.press(KeyCode::Esc).is_none());
        assert!(
            !d.render().contains("Persistent notification"),
            "{sequence}"
        );
    }
}

#[test]
fn contextual_and_direct_notification_dismissal_follow_configured_bindings() {
    use crate::config::KeyBinding;
    let config = std::collections::HashMap::from([
        ("clear".into(), KeyBinding::One("f9".into())),
        ("dismiss_notification".into(), KeyBinding::One("f8".into())),
    ]);
    let mut d = TestDashboard::new(100, 24);
    let (keymap, warnings) = super::keymap::Keymap::from_config(&config);
    assert!(warnings.is_empty(), "{warnings:?}");
    d.app.keymap = keymap;
    d.app.set_status("First notification".into(), true);
    assert!(!d.render().contains("dismiss oldest"));
    d.app.set_search_filter(Some("project".into()));
    d.press(KeyCode::Esc);
    d.press(KeyCode::Char('x'));
    assert_eq!(d.app.search_filter.as_deref(), Some("project"));
    let out = d.render();
    assert!(out.contains("First notification"), "{out}");
    assert!(!out.contains("dismiss oldest"), "{out}");
    d.press(KeyCode::F(8));
    assert!(!d.render().contains("First notification"));
    assert_eq!(d.app.search_filter.as_deref(), Some("project"));

    d.app.set_status("Second notification".into(), true);
    d.press(KeyCode::F(9));
    assert!(d.app.search_filter.is_none());
    assert!(d.render().contains("Second notification"));
    d.press(KeyCode::F(9));
    assert!(!d.render().contains("Second notification"));
}

#[test]
fn confirmation_review_navigation_preserves_the_prepared_target() {
    for width in [40, 100] {
        let mut d = TestDashboard::new(width, 24);
        queue_test_push(&mut d.app, "/work/reviewed", 40);
        assert!(d.app.show_vcs_confirmation());
        assert!(d.render().contains("Change 00:"));
        for (down, up) in [
            (
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
                KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            ),
            (
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            ),
        ] {
            assert!(d.app.handle_key(down).is_none());
            let out = d.render();
            assert!(!out.contains("Change 00:"), "{out}");
            assert!(d.app.handle_key(up).is_none());
            assert!(d.render().contains("Change 00:"));
        }
        message_mouse(&mut d, MouseEventKind::ScrollDown, (10, 10));
        assert!(!d.render().contains("Change 00:"));
        message_mouse(&mut d, MouseEventKind::ScrollUp, (10, 10));
        assert!(d.render().contains("Change 00:"));
        d.press(KeyCode::End);
        assert!(d.render().contains("Change 39:"));
        let Some(Action::VcsRun(push)) = d.press(KeyCode::Enter) else {
            panic!("Enter must accept the review");
        };
        assert_eq!(push.cwd, "/work/reviewed");
        assert!(d.app.confirmation.is_none());
    }
}

#[test]
fn cancelling_consent_drops_the_reply_and_a_notice_has_no_operation() {
    for key in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let mut d = TestDashboard::new(80, 24);
        let (reply, mut answer) = tokio::sync::oneshot::channel();
        d.app.confirm_action(
            "Install terminal definitions?".into(),
            "allow",
            Action::GrantConsent(reply),
        );
        queue_test_push(&mut d.app, "/work/queued", 1);
        assert!(!d.app.show_vcs_confirmation());
        assert!(d.app.handle_key(key).is_none());
        assert!(matches!(
            answer.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(!d.app.should_quit);
        assert!(d.app.show_vcs_confirmation());
        assert!(d.press_ctrl(KeyCode::Char('c')).is_none());
        assert!(d.app.vcs_commands.is_empty());
        assert!(d.app.confirmation.is_none());
        assert!(!d.app.should_quit);
    }
    let mut d = TestDashboard::new(80, 24);
    d.app.input_mode = InputMode::HostEdit;
    d.app.confirmation = Some(super::confirm::Confirmation::notice(
        "Upgrade server",
        "Cannot upgrade: a session is busy".into(),
    ));
    assert!(d.render().contains("Cannot upgrade"));
    assert!(d.press(KeyCode::Enter).is_none());
    assert!(d.app.confirmation.is_none());
    assert_eq!(d.app.input_mode, InputMode::HostEdit);
}

#[test]
fn panel_confirmations_preserve_context_and_apply_only_the_captured_operation() {
    const CHILD: &str = "CM_TEST_PANEL_CONFIRMATIONS";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::panel_confirmations_preserve_context_and_apply_only_the_captured_operation", "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_RUNTIME_DIR", dir.path().join("run"))
            .output().unwrap();
        assert!(
            output.status.success(),
            "panel confirmations failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use super::{host_edit::HostView, hosts::HostConfig};
    let mut d = TestDashboard::new(100, 30);
    d.app.open_host_edit_from(vec![HostConfig {
        label: "example".into(),
        ssh: Some("example-target".into()),
        disabled: true,
        options: shell_words::split("-L3000:localhost:3000 -D1080").unwrap(),
        ..Default::default()
    }]);
    d.app.host_edit.as_mut().unwrap().cursor = 1;
    d.press(KeyCode::Enter);
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::Details);
    for key in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        d.press(KeyCode::Char('d'));
        assert!(d.render().contains("Remove host?"));
        let order = d.app.host_edit.as_ref().unwrap().host_order();
        d.press(KeyCode::Char('Y'));
        d.press(KeyCode::Char('q'));
        assert!(d.app.confirmation.is_some());
        d.app.handle_key(key);
        assert!(d.app.confirmation.is_none());
        assert!(!d.app.should_quit);
        let state = d.app.host_edit.as_ref().unwrap();
        assert_eq!(state.host_order(), order);
        assert_eq!(state.cursor, 1);
        assert_eq!(state.view, HostView::Details);
        assert_eq!(d.app.input_mode, InputMode::HostEdit);
    }
    d.press(KeyCode::Char('f'));
    let first = d.app.host_edit.as_ref().unwrap().rows[1].forwards[0].clone();
    d.press(KeyCode::Char('d'));
    assert!(d.render().contains("Delete port forward?"));
    d.app.paste_port_forward("9999"); // cannot open an importer behind the overlay
    d.press_ctrl(KeyCode::Char('c'));
    assert!(d.app.host_edit.as_ref().unwrap().forward_view.is_some());
    assert_eq!(d.app.host_edit.as_ref().unwrap().rows[1].forwards.len(), 2);
    d.press(KeyCode::Char('d'));
    // Simulate refreshed ordering: accept must delete the reviewed rule.
    d.app.host_edit.as_mut().unwrap().rows[1]
        .forwards
        .swap(0, 1);
    d.press(KeyCode::Enter);
    let state = d.app.host_edit.as_ref().unwrap();
    assert_eq!(state.rows[1].forwards.len(), 1);
    assert!(!state.rows[1].forwards.contains(&first));
    assert!(state.forward_view.is_some());
    d.press(KeyCode::Esc);
    assert_eq!(d.app.host_edit.as_ref().unwrap().view, HostView::Details);
    d.press(KeyCode::Char('d'));
    d.app.host_edit.as_mut().unwrap().cursor = 0; // selection cannot retarget removal
    d.press(KeyCode::Enter);
    let state = d.app.host_edit.as_ref().unwrap();
    assert_eq!(state.rows.len(), 1);
    assert!(state.rows[0].is_local);
    assert_eq!(state.view, HostView::List);
    assert_eq!(d.app.input_mode, InputMode::HostEdit);
    d.press(KeyCode::Esc);
    d.press(KeyCode::Char(','));
    d.app.extra_prefs.agent_logos = Some(false);
    d.press(KeyCode::Char('R'));
    assert!(d.render().contains("Reset preferences?"));
    d.press_ctrl(KeyCode::Char('c'));
    assert_eq!(d.app.extra_prefs.agent_logos, Some(false));
    assert_eq!(d.app.input_mode, InputMode::Prefs);
    d.press(KeyCode::Char('R'));
    d.press(KeyCode::Enter);
    assert_eq!(d.app.extra_prefs.agent_logos, None);
    assert_eq!(d.app.input_mode, InputMode::Prefs);
    assert!(d.render().contains("Preferences"));
}
