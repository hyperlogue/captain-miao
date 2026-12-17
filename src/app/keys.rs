//! Input dispatch: a crossterm key or mouse event becomes an [`Action`].
//!
//! One entry point per device — [`App::handle_key`] and [`App::handle_mouse`] —
//! both of which give overlays priority before dispatching to [`InputMode`].
//! Which keys mean what follows what is on screen. Only Normal mode goes through the
//! remappable table: it resolves the event to a `Command` via the `Keymap` table and
//! hands it to [`App::run_command`], which is the one place a `Command` becomes
//! a side effect. Every other mode (Search, the pickers, DirEdit, HostEdit,
//! Help, Messages) keeps fixed keys and has its own `handle_*_key`. Confirmations
//! overlay these modes and consume input before the underlying screen.
//!
//! The split from `keymap.rs` is deliberate: that module owns the *table* and
//! nothing else, so a remap is a config question and never a code change here.
//!
//! Handlers return `Option<Action>` rather than doing the work. Anything that
//! spawns a window, reaches a host, or blocks is described as an `Action` and
//! executed by the event loop in `run.rs`; what stays here is pure enough to
//! test by feeding keys to an `App`.

use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::agent::{AgentKind, ResumeCandidate};
use crate::state::{HostId, LauncherState, SessionStatus};
use crate::terminal::TabTarget;

use super::keymap::{Chord, Command};
use super::picker::{PickerEvent, TextInputEvent};
use super::{Action, App, DragTarget, InputMode, PickerKind, SessionFlag};

/// Max gap between two left-clicks on the same row to count as a double-click.
const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(500);

// =============================================================================
// Entry points: one per input device
// =============================================================================

/// The backend `Ctrl-t` lands on next, in the enabled preference order.
///
/// A default outside the list lands on the first enabled agent. An empty list
/// leaves it unchanged rather than offering a disabled agent.
pub(super) fn cycle_agent(current: AgentKind, enabled: &[AgentKind]) -> AgentKind {
    match enabled.iter().position(|a| *a == current) {
        Some(cur) => enabled[(cur + 1) % enabled.len()],
        None => enabled.first().copied().unwrap_or(current),
    }
}

impl App {
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        // Releases are not another invocation of the key's action.
        if key.kind == KeyEventKind::Release {
            return None;
        }
        // Further input cancels a queued Enter. FocusSelected re-arms it;
        // ordinary cursor movement explicitly selects its new row below.
        self.launches.cancel_activation();
        // The visible confirmation consumes Ctrl+C as rejection before quit.
        // Startup announcements retain priority over a queued recovery prompt.
        if self.upgrade_notices.is_none() && self.confirmation.is_some() {
            return self.handle_confirmation_key(key);
        }
        // Ctrl+c quits when no confirmation owns the keyboard. Extra modifiers
        // describe a different chord and must not silently turn it into quit.
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('c')
            && key.kind == KeyEventKind::Press
        {
            self.should_quit = true;
            return None;
        }
        if self.upgrade_notices.is_some() {
            return self.handle_upgrade_notices_key(key);
        }
        if self.launch_options.is_some() {
            return self.handle_launch_options_key(key);
        }
        match self.input_mode {
            InputMode::Normal if self.session_detail => self.handle_session_detail_key(key),
            InputMode::Normal => self.handle_normal_key(key),
            InputMode::Search => self.handle_search_key(key),
            InputMode::Picker => self.handle_picker_key(key),
            InputMode::Help => self.handle_help_key(key),
            InputMode::DirEdit => self.handle_dir_edit_key(key),
            InputMode::HostEdit => self.handle_host_edit_key(key),
            InputMode::Messages => {
                self.handle_message_log_key(key);
                None
            }
            InputMode::Prefs => self.handle_prefs_key(key),
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Action> {
        if !matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Up(_)) {
            self.launches.cancel_activation();
        }
        if self.upgrade_notices.is_some() {
            return self.handle_upgrade_notices_mouse(mouse);
        }
        if let Some(confirmation) = self.confirmation.as_mut() {
            confirmation.handle_mouse(mouse.kind);
            return None;
        }
        if self.input_mode == InputMode::Messages {
            return self.handle_message_log_mouse(mouse);
        }
        if self.input_mode == InputMode::Help {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.help_scroll = self.help_scroll.saturating_sub(3),
                MouseEventKind::ScrollDown => self.help_scroll = self.help_scroll.saturating_add(3),
                _ => {}
            }
            return None;
        }
        if self.notifications.handle_mouse(mouse) {
            if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                self.drag = None;
            }
            return None;
        }
        // Only process mouse events in Normal mode; inputs/pickers consume keys only.
        // The session record is modal too: a click must not change the row
        // underneath it.
        if self.input_mode != InputMode::Normal || self.session_detail {
            return None;
        }
        let pt = (mouse.column, mouse.row);
        let in_logo = self
            .logo
            .rect
            .map(|r| r.contains(pt.into()))
            .unwrap_or(false);
        let in_table = self
            .last_table_rect
            .map(|r| r.contains(pt.into()))
            .unwrap_or(false);
        let in_preview = self
            .last_preview_rect
            .map(|r| r.contains(pt.into()))
            .unwrap_or(false);

        // Border hit-test for resize drags (±1 tolerance). The narrow layout
        // stacks the panels vertically with an auto-sized detail height, so its
        // borders aren't draggable — the wide-only split resize stays inert.
        let vsplit_border_col = self.last_detail_rect.map(|r| r.x.saturating_sub(1));
        let hsplit_border_row = self.last_preview_rect.map(|r| r.y.saturating_sub(1));
        let on_vsplit = !self.narrow_layout
            && vsplit_border_col.is_some_and(|c| {
                (mouse.column as i32 - c as i32).abs() <= 1
                    && self
                        .last_detail_rect
                        .is_some_and(|r| mouse.row >= r.y && mouse.row < r.y + r.height)
            });
        let on_hsplit = !self.narrow_layout
            && hsplit_border_row.is_some_and(|r0| {
                (mouse.row as i32 - r0 as i32).abs() <= 1
                    && self
                        .last_preview_rect
                        .is_some_and(|r| mouse.column >= r.x && mouse.column < r.x + r.width)
            });

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if in_logo => {
                // Clicking the paw logo kicks off its little celebration.
                self.start_logo_anim(Instant::now());
                return None;
            }
            MouseEventKind::Down(MouseButton::Left) if on_vsplit => {
                self.drag = Some(DragTarget::VerticalSplit);
                return None;
            }
            MouseEventKind::Down(MouseButton::Left) if on_hsplit => {
                self.drag = Some(DragTarget::HorizontalSplit);
                return None;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.drag.is_some() => {
                match self.drag {
                    Some(DragTarget::VerticalSplit) => {
                        // Detail panel width = right-edge of top area - mouse column.
                        // Use table rect's right edge as a proxy for top_area.right().
                        if let Some(tbl) = self.last_table_rect {
                            let right = tbl.x + tbl.width;
                            let new_width = right.saturating_sub(mouse.column);
                            let min_detail: u16 = 20;
                            let min_table: u16 = 30;
                            let max_detail = (tbl.width + self.detail_width)
                                .saturating_sub(min_table)
                                .max(min_detail);
                            self.detail_width = new_width.clamp(min_detail, max_detail);
                        }
                    }
                    Some(DragTarget::HorizontalSplit) => {
                        if let Some(prev) = self.last_preview_rect {
                            let bottom = prev.y + prev.height;
                            let new_height = bottom.saturating_sub(mouse.row);
                            let min_preview: u16 = 4;
                            let total = prev.height
                                + (prev
                                    .y
                                    .saturating_sub(self.last_table_rect.map_or(prev.y, |t| t.y)));
                            let max_preview = total.saturating_sub(6).max(min_preview);
                            self.preview_height = new_height.clamp(min_preview, max_preview);
                        }
                    }
                    None => {}
                }
                return None;
            }
            MouseEventKind::Up(MouseButton::Left) if self.drag.is_some() => {
                self.drag = None;
                return None;
            }
            _ => {}
        }

        // If a drag is in progress, swallow other mouse events to avoid interference.
        if self.drag.is_some() {
            return None;
        }

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if in_table => {
                let rect = self.last_table_rect?;
                let Some(row) = self.table_row_at(mouse.row, rect) else {
                    self.last_click = None;
                    return None;
                };
                self.select_table_row(row.clone());

                let now = Instant::now();
                let is_double = self.last_click.as_ref().is_some_and(|(t, r)| {
                    *r == row && now.duration_since(*t) <= DOUBLE_CLICK_THRESHOLD
                });
                if is_double {
                    self.last_click = None;
                    // Same focus-or-attach decision as Enter (the first click
                    // already selected this row), so double-clicking a running
                    // remote row with no local window attaches it over ssh.
                    return self.focus_selected();
                }
                self.last_click = Some((now, row));
                None
            }
            MouseEventKind::ScrollUp if in_preview => {
                self.scroll_preview_up();
                None
            }
            MouseEventKind::ScrollDown if in_preview => {
                self.scroll_preview_down();
                None
            }
            MouseEventKind::ScrollUp if in_table => {
                self.select_prev();
                None
            }
            MouseEventKind::ScrollDown if in_table => {
                self.select_next();
                None
            }
            _ => None,
        }
    }

    // =============================================================================
    // Normal mode, and the command table
    // =============================================================================

    fn handle_session_detail_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.session_detail = false;
                None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.session_detail_scroll = self.session_detail_scroll.saturating_add(1);
                None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.session_detail_scroll = self.session_detail_scroll.saturating_sub(1);
                None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.session_detail_scroll = 0;
                None
            }
            // The draw clamps this to the last line that still fills the popup.
            KeyCode::Char('G') | KeyCode::End => {
                self.session_detail_scroll = usize::MAX;
                None
            }
            _ => None,
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) -> Option<Action> {
        // Capture any half-typed chord and clear both flags up front, so an
        // unrelated key seen mid-sequence cancels it rather than being invisible
        // to it.
        let pending_prefix = std::mem::take(&mut self.pending_prefix);
        let was_g = std::mem::take(&mut self.pending_g);
        let chord = Chord::from_event(key);

        // Completing or extending a leader/prefix sequence (e.g. `Space e`,
        // `Space v p`). A key that continues a longer binding waits. On a miss
        // the key is swallowed — this is what keeps `Space` + an unbound key
        // from falling through to a destructive single-key command like `X`.
        // A sequence that is both a complete binding and a prefix of a longer
        // one extends; the shorter command is unreachable.
        if !pending_prefix.is_empty() {
            let mut seq = pending_prefix;
            seq.push(chord);
            if self.keymap.is_prefix_seq(&seq) {
                self.pending_prefix = seq;
                return None;
            }
            return match self.keymap.lookup(&seq) {
                Some(cmd) => self.run_command(cmd),
                None => None,
            };
        }

        // The fixed g g fallback consumes its second chord, just like a
        // configured prefix. An unknown g X sequence must never kill a row.
        // A configured binding/prefix on g takes precedence when it begins.
        if was_g {
            if key.code == KeyCode::Char('g') && key.modifiers.is_empty() {
                self.select_visible_by_index(0);
            }
            return None;
        }

        // A configured prefix (the leader, by default `Space`): wait for the
        // next chord. A two-chord prefix such as `Space v` is the same path
        // once the first chord has been stored above.
        if self.keymap.is_prefix(chord) {
            self.pending_prefix = vec![chord];
            return None;
        }

        // Start a `g g` sequence (only when `g` isn't itself a configured key).
        if key.code == KeyCode::Char('g')
            && key.modifiers.is_empty()
            && self.keymap.lookup_single(chord).is_none()
        {
            self.pending_g = true;
            return None;
        }

        if let Some(cmd) = self.keymap.lookup_single(chord) {
            return self.run_command(cmd);
        }

        // Digit selectors are fixed (not remappable): plain `1..9` move the
        // cursor to the N-th visible row; `Ctrl+1..9` also focus its window.
        if let KeyCode::Char(c @ '1'..='9') = key.code {
            let idx = (c as u8 - b'1') as usize;
            if key.modifiers == KeyModifiers::CONTROL {
                return self.focus_visible_by_index(idx);
            }
            if key.modifiers.is_empty() {
                return self.select_visible_by_index(idx);
            }
        }

        None
    }

    /// Execute a resolved keymap command. Split out from key dispatch so the
    /// same body serves any key (default or remapped) bound to the command.
    fn run_command(&mut self, cmd: Command) -> Option<Action> {
        self.run_command_for(cmd, None)
    }

    /// Resolve actions on an explicit refreshed row when replaying a queued
    /// command. Never move the cursor to dispatch an earlier keystroke.
    pub(super) fn run_command_for(
        &mut self,
        cmd: Command,
        refreshed: Option<LauncherState>,
    ) -> Option<Action> {
        let has_target = refreshed.is_some() || self.selected_session_ref().is_some();
        let target = |app: &mut App| {
            let s = refreshed.or_else(|| app.selected_session())?;
            (!app.defer_session_command(&s, cmd)).then_some(s)
        };
        match cmd {
            Command::SelectNext => {
                self.select_next();
                None
            }
            Command::SelectPrev => {
                self.select_prev();
                None
            }
            Command::JumpBottom => {
                if let Some(row) = self.ranked_table_rows().pop() {
                    self.select_table_row(row);
                }
                None
            }
            Command::FocusSelected => self.focus_selected(),
            Command::NewSession => {
                let (agent, host, cwd) = if has_target {
                    let s = target(self)?;
                    (s.agent, s.host, s.cwd)
                } else if let Some(launch) = self.launches.selected() {
                    let window = &launch.request.window;
                    (
                        launch.request.agent,
                        window.host.clone(),
                        window.cwd.clone(),
                    )
                } else {
                    self.open_workdir_picker();
                    return None;
                };
                Some(Action::NewSessionSplit {
                    options: Default::default(),
                    agent,
                    host,
                    cwd,
                    worktree: None,
                })
            }
            Command::NewSessionPrompt => {
                self.open_workdir_picker();
                None
            }
            Command::ResumePicker => Some(Action::FetchResumeList {
                // One host at a time, defaulting to the persisted default host;
                // `Ctrl-h` in the picker switches (§9).
                host: self.default_host_or_local(),
            }),
            Command::ForkSession => {
                let s = target(self)?;
                // Not every backend can branch a resume
                // (`AgentCapabilities::fork`). Drop the key on one that
                // can't, rather than run a plain resume under the name "fork" —
                // continuing the session in place is the single outcome someone
                // pressing `f` is trying to avoid, and it would look like it
                // had worked.
                if !s.agent.capabilities().fork {
                    return None;
                }
                // A fork follows the **focused session's** host, never the
                // default: forking is about *this* session, and its transcript
                // lives on that machine. A remote fork lands in that host's pool
                // and auto-attaches like any open (§9).
                //
                // Say so when there is no id, rather than returning `None` into
                // silence — the treatment `CopySessionId` below already gives
                // the identical condition. Usually this is the first second of
                // a session and the message is never seen, but a backend can
                // also lose its id path wholesale (opencode's first cut named
                // none), and a key that does nothing with no explanation is the
                // worst version of that. Deliberately not phrased "yet":
                // nothing promises the id ever arrives.
                let Some(session_id) = self.index_of(&s).live_session_id(&s).map(str::to_string)
                else {
                    self.set_status("No session id known for this session".to_string(), true);
                    return None;
                };
                // The fork lands per the current layout (`resolve_spawn_target`),
                // not next to the session's window.
                Some(Action::ResumeSession {
                    agent: s.agent,
                    cwd: s.cwd,
                    session_id,
                    fork: true,
                    host: s.host,
                })
            }
            Command::CopySessionId => {
                // Yank the selected session's id to the clipboard. The id isn't
                // known until the backend writes it (early in startup), so give
                // explicit feedback rather than silently doing nothing.
                let s = self.selected_session()?;
                match self.index_of(&s).live_session_id(&s) {
                    Some(sid) => Some(Action::CopySessionId(sid.to_string())),
                    None => {
                        self.set_status("No session id available yet".to_string(), true);
                        None
                    }
                }
            }
            Command::CloseSession => {
                let s = target(self)?;
                // The local window to close alongside the signal, resolved through
                // the binding: a local session's own window, an attached remote's
                // `ssh attach` window, or `None` for a remote we aren't attached to
                // (signal only) — §6.
                let window_id = self.window_id_for_session(&s);
                let window_pid = self.window_process_pid(&s);
                Some(Action::KillSession {
                    key: s.key(),
                    host: s.host,
                    window_id,
                    window_pid,
                })
            }
            Command::DetachRemote => {
                let s = target(self)?;
                // Detach only makes sense for a **pooled** session we're
                // attached to: an unpooled session *is* its window, so closing
                // it would lose the session — that's `X`. Keyed on the *row*
                // rather than on its host's `pooled` capability, because those
                // two answers come apart on this machine: a direct-local
                // dashboard pools nothing itself, yet still lists the sessions
                // its daemon holds for a remote client, and `D` on one of those
                // is the ordinary detach. Closes the attach window and leaves
                // the pooled session running; the row stays and Enter
                // re-attaches.
                let Some(token) = s.pool_session.clone() else {
                    let hint = self
                        .keymap
                        .primary_key(Command::CloseSession)
                        .map(|key| format!("; use {key} to close a local one"))
                        .unwrap_or_default();
                    self.set_status(format!("Detach is for pooled sessions{hint}"), true);
                    return None;
                };
                match self.window_id_for_session(&s) {
                    Some(window_id) => Some(Action::DetachRemote {
                        host: s.host,
                        token,
                        window_id,
                    }),
                    None => {
                        self.set_status("Not attached to this session".to_string(), true);
                        None
                    }
                }
            }
            Command::MoveToTab => {
                let s = target(self)?;
                // zellij can't reparent a pane across tabs; the key is offered
                // only when the backend supports the move.
                if !self.capabilities.move_to_tab {
                    self.set_status(
                        "Moving to another tab is not supported by this terminal backend"
                            .to_string(),
                        true,
                    );
                    return None;
                }
                self.window_id_for_session(&s).map(Action::FetchTabsForMove)
            }
            Command::ShellTab => {
                let s = target(self)?;
                Some(Action::OpenShellTab {
                    host: s.host,
                    cwd: s.cwd,
                })
            }
            Command::JumpAttention => {
                self.jump_to_next_attention();
                None
            }
            Command::RefreshPreview => {
                // Nothing to re-fetch on a backend that can't read a window at
                // all (Ghostty); say why rather than claim a refresh that the
                // fetch loop will decline anyway.
                if !self.capabilities.capture {
                    self.set_status(
                        "This terminal backend exposes no way to read a window, so there is \
                         nothing to preview"
                            .to_string(),
                        true,
                    );
                    return None;
                }
                self.request_preview_refresh();
                self.set_status("Refreshing preview…".to_string(), false);
                None
            }
            Command::ScrollPreviewUp => {
                self.scroll_preview_up();
                None
            }
            Command::ScrollPreviewDown => {
                self.scroll_preview_down();
                None
            }
            Command::ScrollPreviewLeft => {
                self.scroll_preview_left();
                None
            }
            Command::ScrollPreviewRight => {
                self.scroll_preview_right();
                None
            }
            Command::TogglePin => {
                let s = target(self)?;
                self.toggle_session_flag(super::flag_key(&s), SessionFlag::Pin);
                None
            }
            Command::ToggleFollowUp => {
                let s = target(self)?;
                // Only allow toggling "needs input" on sessions that are Idle
                // (nothing else is happening, so marking makes sense) or already
                // carry the needs-input overlay (so the user can clear it).
                let allowed = self.is_follow_up(&super::flag_key(&s))
                    || matches!(s.status, SessionStatus::Idle | SessionStatus::Compacted);
                if allowed {
                    self.toggle_session_flag(super::flag_key(&s), SessionFlag::FollowUp);
                } else {
                    self.set_status(
                        "needs-input only works on idle or needs-input sessions".to_string(),
                        false,
                    );
                }
                None
            }
            Command::Search => {
                self.input_mode = InputMode::Search;
                self.search_input.clear();
                self.set_search_filter(None);
                None
            }
            Command::ClearSearch => {
                if self.search_filter.is_some() {
                    self.set_search_filter(None);
                } else {
                    self.notifications.dismiss_oldest();
                }
                self.status_msg = None;
                None
            }
            Command::Help => {
                self.help_scroll = 0;
                self.input_mode = InputMode::Help;
                None
            }
            Command::DismissNotification => {
                self.notifications.dismiss_oldest();
                None
            }
            Command::MessageLog => {
                self.open_message_log();
                None
            }
            Command::Preferences => {
                self.open_prefs();
                None
            }
            Command::SessionDetail => {
                self.session_detail = !self.session_detail;
                if self.session_detail {
                    self.session_detail_scroll = 0;
                }
                None
            }
            Command::VcsPush | Command::VcsPull => {
                if !has_target {
                    self.set_status("no session selected".into(), true);
                    return None;
                }
                let s = target(self)?;
                Some(Action::VcsPrepare {
                    host: s.host,
                    cwd: s.cwd,
                    push: cmd == Command::VcsPush,
                })
            }
            Command::Quit => {
                self.should_quit = true;
                None
            }
            Command::TogglePreview => {
                self.preview_visible = !self.preview_visible;
                None
            }
            Command::ToggleDetail => {
                self.detail_visible = !self.detail_visible;
                None
            }
            Command::RestartSelected => {
                self.request_restart_selected();
                None
            }
            Command::RestartAll => {
                self.request_restart_all();
                None
            }
            Command::EditDir => {
                self.open_dir_edit();
                None
            }
            Command::ToggleTaskIdle => {
                self.toggle_task_idle();
                None
            }
            Command::ToggleKeepAwake => {
                self.toggle_prevent_sleep();
                None
            }
            Command::DefaultAgent => {
                self.open_default_agent_picker();
                None
            }
            Command::StealAttach => {
                let s = target(self)?;
                let Some(pool_session) = s.pool_session.clone() else {
                    self.set_status(
                        "Steal only applies to pooled sessions (this one owns its window)"
                            .to_string(),
                        true,
                    );
                    return None;
                };
                // The host overlays libshpool's live attached bit onto each row,
                // so we can tell the user whether anyone is actually there —
                // and skip the confirm entirely when nobody is. `None` means the
                // bit is unknown (the pool couldn't be read), so we still ask.
                if s.attached == Some(false) {
                    return Some(Action::AttachRemoteRunning {
                        host: s.host,
                        pool_session,
                        force: false,
                    });
                }
                self.confirm_action(
                    "Another terminal is attached — kick it?".to_string(),
                    "attach",
                    Action::AttachRemoteRunning {
                        host: s.host,
                        pool_session,
                        force: true,
                    },
                );
                None
            }
            Command::AttachAll => self.request_attach_all(),
            Command::SessionsLayout => {
                // On a backend with no shared-tab arrangement (tmux) both layouts
                // spawn a tab per session, so the toggle would only flip a label.
                if !self.capabilities.layout_is_a_choice() {
                    self.set_status(
                        "This terminal backend gives every session its own tab; \
                         there is no other layout to switch to"
                            .to_string(),
                        true,
                    );
                    return None;
                }
                self.toggle_sessions_layout();
                None
            }
            Command::ManageHosts | Command::DefaultHost => {
                if super::REMOTE_ENABLED {
                    self.open_host_edit();
                } else {
                    self.set_status(
                        "Remote hosts are a work in progress — rebuild with `--features remote`"
                            .to_string(),
                        true,
                    );
                }
                None
            }
        }
    }

    // =============================================================================
    // Search
    // =============================================================================

    fn handle_search_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace
                if key.code == KeyCode::Esc
                    || (key.modifiers.is_empty() && self.search_input.is_empty()) =>
            {
                self.input_mode = InputMode::Normal;
                self.set_search_filter(None);
                self.search_input.clear();
                None
            }
            KeyCode::Enter => {
                self.input_mode = InputMode::Normal;
                let filter = self.current_search_filter();
                self.set_search_filter(filter);
                self.search_input.clear();
                None
            }
            // Editing (insert, backspace, cursor motion, readline keys) is
            // delegated to the shared `TextInput`, which — unlike the old bare
            // buffer — guards its Char arm against Ctrl/Alt, so a stray Ctrl-U
            // no longer types a literal `u` into the filter. Re-apply the live
            // filter only when the buffer actually changed.
            _ => {
                if matches!(self.search_input.handle_key(key), TextInputEvent::Changed) {
                    let filter = self.current_search_filter();
                    self.set_search_filter(filter);
                }
                None
            }
        }
    }

    /// The current Search-mode buffer as a filter: `None` when empty.
    fn current_search_filter(&self) -> Option<String> {
        (!self.search_input.is_empty()).then(|| self.search_input.text().to_string())
    }

    /// Synchronous check for the direct-local picker before the runtime starts.
    /// The interactive picker schedules validation on the selected host.
    fn host_dir_exists(&self, host: &HostId, path: &str) -> bool {
        let Some(backend) = self.backend_for(host) else {
            return false;
        };
        match backend {
            // The injected probe (real fs in production, a stub in tests) keeps
            // the local arm runtime-free, so the picker's unit tests can call
            // it. It takes a *real* path: `path` is host-canonical (§3), and
            // `Path::is_dir` doesn't expand a `~` — nothing here is a shell.
            crate::backend::Backend::Local(_) => {
                (self.dir_exists)(&cm_core::paths::expand_home(path, &self.home_dir))
            }
            crate::backend::Backend::Remote(_) => false,
        }
    }

    /// Both launch paths use the highlighted directory, including when the
    /// input is only a filter fragment. Capture it before changing hosts.
    pub(super) fn selected_workdir(&self) -> String {
        let Some(active) = self.picker.as_ref() else {
            return String::new();
        };
        let filtered = active.picker.filtered();
        let typed = active.picker.input.text().trim();
        filtered
            .get(active.picker.cursor.min(filtered.len().saturating_sub(1)))
            .and_then(|&i| active.picker.items[i].payload.clone())
            .or_else(|| (!typed.is_empty()).then(|| super::canonicalize_typed_workdir(typed)))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    /// Validate without consuming the picker on failure, so either view can
    /// show its own inline error and let the user correct the launch.
    pub(super) fn submit_workdir(&mut self) -> Option<Action> {
        let active = self.picker.as_ref()?;
        let PickerKind::Workdir {
            agent,
            host,
            worktree,
            ..
        } = &active.kind
        else {
            return None;
        };
        let agent = *agent;
        let host = host.clone();
        if !self.launcher.available(agent) {
            self.picker
                .as_mut()?
                .picker
                .set_error("Harness unavailable on this host. Choose another harness or host.");
            return None;
        }
        let worktree = worktree.as_ref().map(|a| a.requested_name());
        let cwd = self.selected_workdir();
        if cwd.is_empty() {
            return None;
        }
        if self.launcher.waiting_for_initial() {
            self.launcher.pending_directory = Some(cwd);
            return None;
        }
        match self.launch_workdir(agent, host, cwd, worktree) {
            Ok(action) => Some(action),
            Err(error) => {
                if let Some(active) = self.picker.as_mut() {
                    active.picker.set_error(error);
                }
                None
            }
        }
    }

    pub(super) fn launch_workdir(
        &mut self,
        agent: AgentKind,
        host: crate::state::HostId,
        cwd: String,
        worktree: Option<String>,
    ) -> Result<Action, String> {
        // Paths here are **host-canonical** throughout (§3): what the picker
        // shows is the wire string, a typed `~` stays a `~`, and the host itself
        // expands it — both for the existence checks below and for the launch.
        // Nothing on this side needs to know any machine's `$HOME`.

        if !self
            .backend_for(&host)
            .is_some_and(crate::backend::Backend::can_query_directories)
        {
            return Err(format!("{} unreachable", host.0));
        }
        if cwd.is_empty() {
            return Err("Choose a directory before launching".into());
        }
        // The SSH Tower picker resolves relative queries against the host's
        // home. Pass the same directory to session.open, which requires a
        // host-canonical path.
        let cwd = if self
            .backend_for(&host)
            .is_some_and(crate::backend::Backend::is_ssh_tower)
            && cwd != "~"
            && !cwd.starts_with("~/")
            && !cwd.starts_with('/')
        {
            format!("~/{cwd}")
        } else {
            cwd
        };
        if self.persistence.is_some()
            || matches!(
                self.backend_for(&host),
                Some(crate::backend::Backend::Remote(_))
            )
        {
            return Ok(Action::ValidateWorkdir {
                options: self.launcher.options.clone(),
                agent,
                host,
                cwd,
                worktree,
            });
        }
        if !self.host_dir_exists(&host, &cwd) {
            return Err(format!("Not a directory: {cwd}"));
        }

        self.picker = None;
        self.launch_options = None;
        let options = std::mem::take(&mut self.launcher.options);
        self.close_launcher();
        self.input_mode = InputMode::Normal;
        Ok(Action::NewSessionSplit {
            options,
            agent,
            cwd,
            host,
            worktree,
        })
    }

    /// Check ownership again at selection time. Tower can reattach a running
    /// owner even when its row appeared after the picker was opened.
    pub(super) fn resume_action(&mut self, host: HostId, c: ResumeCandidate) -> Option<Action> {
        let backend = self.backend_for(&host);
        if self.sessions.iter().any(|s| {
            s.host == host
                && s.agent == c.agent
                && s.session_id.as_deref() == Some(c.session_id.as_str())
                && backend.is_none_or(|b| !b.can_reuse_owner(s))
        }) || backend.is_some_and(|b| b.blocks_resume(c.agent, &c.session_id))
        {
            self.set_status(
                format!(
                    "{} conversation is already managed on this host; use its existing row to attach or restart",
                    c.agent.label(),
                ),
                true,
            );
            return None;
        }
        Some(Action::ResumeSession {
            agent: c.agent,
            cwd: c.cwd,
            session_id: c.session_id,
            fork: false,
            host,
        })
    }

    // =============================================================================
    // The pickers
    // =============================================================================

    fn handle_picker_key(&mut self, key: KeyEvent) -> Option<Action> {
        // Further input cancels Enter queued behind the initial catalog.
        self.launcher.pending_directory = None;
        // Held keys must not submit across a focus or overlay transition.
        if key.kind != KeyEventKind::Press
            && (key.code == KeyCode::Enter
                || (key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL))
        {
            return None;
        }
        let host_cycle = (key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('h'))
        .then(|| self.ordered_hosts());
        let Some(active) = self.picker.as_mut() else {
            self.input_mode = InputMode::Normal;
            return None;
        };
        // While naming a worktree the keyboard belongs to that field, so this
        // runs ahead of every other picker binding — including the readline
        // edits and the Ctrl-t/Ctrl-h switches, which would otherwise eat the
        // ordinary letters a name is made of. Enter commits the name and hands
        // the keyboard back to the path input; Esc disarms the request
        // entirely, which is the only way `Ctrl-g` can be taken back.
        if let PickerKind::Workdir {
            worktree: Some(arm),
            ..
        } = &mut active.kind
            && arm.naming
        {
            match key.code {
                KeyCode::Enter => {
                    arm.naming = false;
                    active.picker.inactive_input = false;
                }
                KeyCode::Esc => {
                    if let PickerKind::Workdir { worktree, .. } = &mut active.kind {
                        *worktree = None;
                        active.picker.inactive_input = false;
                    }
                }
                _ => {
                    arm.name.handle_key(key);
                }
            }
            return None;
        }
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('o') {
            if matches!(active.kind, PickerKind::Workdir { .. }) {
                if key.kind == KeyEventKind::Press {
                    self.toggle_launcher_focus();
                }
            } else {
                self.open_launch_options();
            }
            return None;
        }
        if matches!(active.kind, PickerKind::Workdir { .. }) {
            if key.modifiers == KeyModifiers::CONTROL
                && let KeyCode::Char(c @ ('y' | 'r')) = key.code
            {
                if key.kind == KeyEventKind::Press {
                    self.cycle_launch_setting(if c == 'y' { 2 } else { 3 });
                }
                return None;
            }
            if key.modifiers == KeyModifiers::CONTROL
                && let KeyCode::Char(c @ '1'..='6') = key.code
            {
                if key.kind == KeyEventKind::Press {
                    self.pick_directory((c as u8 - b'1') as usize);
                }
                return None;
            }
            if key.code == KeyCode::Tab && key.modifiers.is_empty() {
                if key.kind == KeyEventKind::Press && self.launcher.focus.is_none() {
                    self.fill_directory(false);
                }
                return None;
            }
            if self.launcher.focus.is_some() {
                if key.kind != KeyEventKind::Press {
                    return None;
                }
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    return self.submit_workdir();
                }
                self.settings_key(key);
                return None;
            }
            let parent = key.code == KeyCode::Char('l') && key.modifiers == KeyModifiers::CONTROL;
            if parent
                || (key.code == KeyCode::Right
                    && key.modifiers.is_empty()
                    && active.picker.input.cursor() == active.picker.input.text().len())
            {
                self.fill_directory(parent);
                return None;
            }
        }
        // Ctrl-D in the workdir picker forgets the highlighted recent cwd.
        // Intercept before the picker forwards it to TextInput as readline
        // delete-forward, which would otherwise be mostly a no-op here.
        if matches!(active.kind, PickerKind::Workdir { .. })
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('d'))
        {
            self.delete_selected_recent_cwd_in_picker();
            return None;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('t')
            && let PickerKind::Workdir { agent, .. } = &active.kind
        {
            let current = *agent;
            let next = cycle_agent(current, &self.enabled_harnesses());
            self.select_harness(next);
            return None;
        }
        // Ctrl-G in the workdir picker arms an isolated **g**it worktree for
        // this launch — the agent creates it (see `AgentKind::worktree_args`),
        // so the key is offered only for an agent that has the concept and is
        // otherwise reported rather than silently ignored. Per-launch only:
        // nothing about it is persisted.
        //
        // Deliberately *not* `Ctrl-W`, the obvious mnemonic: the picker's path
        // input binds it to readline delete-previous-word (pinned by
        // `picker_readline_ctrl_w_deletes_prev_word`), and an intercept here
        // would take it away from every path the user types. Same reason
        // `Ctrl-T`/`Ctrl-H` sit where they do — `a`/`e`/`b`/`f`/`d`/`u`/`k` are
        // all spoken for by the input.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('g'))
            && let PickerKind::Workdir {
                agent, worktree, ..
            } = &mut active.kind
        {
            if !agent.capabilities().worktrees {
                let label = agent.label();
                self.set_status(format!("{label} has no worktree support"), true);
                return None;
            }
            // Arming drops straight into the name field, so `Ctrl-g` + Enter is
            // the auto-named case and `Ctrl-g` + text + Enter is the named one —
            // no separate key to reach the name, and no way to arm without
            // being shown that naming was an option. Pressing it while already
            // armed disarms.
            self.workdir_generation = self.workdir_generation.wrapping_add(1);
            active.picker.inactive_input = worktree.is_none();
            *worktree = match worktree.take() {
                Some(_) => None,
                None => Some(super::WorktreeArm {
                    naming: true,
                    ..Default::default()
                }),
            };

            return None;
        }
        // Ctrl-H in the workdir picker cycles the host this launch opens on —
        // in the Hosts panel's order — a per-launch choice. A remote
        // host opens the session in its pty pool and attaches over ssh (§8), and
        // the picker re-seeds its recent dirs / completion / validation against
        // that machine (`reseed_workdir_for_host`).
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('h'))
            && let PickerKind::Workdir { host, .. } = &mut active.kind
        {
            let hosts = host_cycle.as_ref()?;
            let cur = hosts.iter().position(|h| h == host).unwrap_or(0);
            let next = &hosts[(cur + 1) % hosts.len()];
            if host == next {
                return None;
            }
            *host = next.clone();
            // Drop the `active` borrow before the reseed (it re-borrows self).
            self.reseed_workdir_for_host();

            return None;
        }
        // The same `Ctrl-h` in the *resume* picker re-scopes it to the next
        // host. Scoping to one host at a time is what replaced the cross-host
        // union (§9); the switch is the affordance that makes that cheap.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('h'))
            && let PickerKind::Resume { host, .. } = &active.kind
        {
            let hosts = host_cycle.as_ref()?;
            let cur = hosts.iter().position(|h| h == host).unwrap_or(0);
            let next = hosts[(cur + 1) % hosts.len()].clone();
            return Some(Action::SwitchResumeHost { host: next });
        }
        let before = active.picker.input.text().to_string();
        let workdir = matches!(active.kind, PickerKind::Workdir { .. });
        match active.picker.handle_key(key) {
            PickerEvent::Moved => {
                // A move is the user naming a directory, so the workdir picker
                // re-pins to it — that pin is what a later `Ctrl-h` restores.
                if workdir {
                    self.workdir_generation = self.workdir_generation.wrapping_add(1);
                    self.repin_workdir_from_cursor();
                }
                None
            }
            PickerEvent::Noop => {
                if workdir
                    && self
                        .picker
                        .as_ref()
                        .is_some_and(|a| a.picker.input.text() != before)
                {
                    self.search_changed();
                }
                None
            }
            PickerEvent::Cancel => {
                // Take the picker out (releasing the `active` borrow) before
                // touching `self.input_mode`. Cancelling the emoji picker drops
                // back into the still-open directory editor; every other picker
                // returns to Normal.
                let active = self.picker.take().expect("picker was Some just above");
                self.close_launcher();
                self.input_mode = match active.kind {
                    PickerKind::Emoji => InputMode::DirEdit,
                    PickerKind::HostEmoji => InputMode::HostEdit,
                    _ => InputMode::Normal,
                };
                None
            }
            PickerEvent::Submit(idx) => {
                // The workdir picker needs a filesystem check and may keep the
                // popup open on a bad path, so it must not consume the picker
                // up front. Hand it off before taking ownership.
                if matches!(
                    self.picker.as_ref().map(|a| &a.kind),
                    Some(PickerKind::Workdir { .. })
                ) {
                    return self.submit_workdir();
                }
                // Take the picker out before calling `&self` methods below.
                let active = self.picker.take().expect("picker was Some just above");
                self.close_launcher();
                self.input_mode = InputMode::Normal;
                match active.kind {
                    PickerKind::MoveTab { window_id, tabs } => {
                        let target = if idx < tabs.len() {
                            TabTarget::Existing(tabs[idx].id.clone())
                        } else {
                            TabTarget::New
                        };
                        Some(Action::MoveWindow(window_id, target))
                    }
                    PickerKind::Resume {
                        host,
                        mut candidates,
                        ..
                    } => {
                        if idx >= candidates.len() {
                            return None;
                        }
                        let c = candidates.swap_remove(idx);
                        self.resume_action(host, c)
                    }
                    // Handled above via `submit_workdir` before the take.
                    PickerKind::Workdir { .. } => None,
                    PickerKind::DefaultAgent => {
                        let chosen = active
                            .picker
                            .items
                            .get(idx)
                            .and_then(|it| it.payload.as_deref())
                            .and_then(AgentKind::from_cli);
                        if let Some(a) = chosen {
                            if let Some(i) = self.agent_order.iter().position(|(x, _)| *x == a) {
                                self.agent_order[i].1 = true;
                                let item = self.agent_order.remove(i);
                                self.agent_order.insert(0, item);
                            }
                            self.persist_agent_order();
                            self.set_status(format!("Default backend: {}", a.label()), false);
                        }
                        None
                    }
                    PickerKind::Emoji => {
                        // The chosen emoji rides in `payload`; drop it into the
                        // editor's icon field and return there (not Normal).
                        if let Some(emoji) = active
                            .picker
                            .items
                            .get(idx)
                            .and_then(|it| it.payload.clone())
                        {
                            self.apply_emoji_pick(&emoji);
                        } else {
                            self.input_mode = InputMode::DirEdit;
                        }
                        None
                    }
                    PickerKind::HostEmoji => {
                        if let Some(emoji) = active
                            .picker
                            .items
                            .get(idx)
                            .and_then(|it| it.payload.clone())
                        {
                            self.apply_host_emoji_pick(&emoji);
                        } else {
                            self.input_mode = InputMode::HostEdit;
                        }
                        None
                    }
                }
            }
            PickerEvent::SubmitFree => {
                // Free input is only enabled for the workdir picker, which
                // resolves and validates the path itself (and may keep the
                // popup open on a bad one) by re-reading the picker text.
                if matches!(
                    self.picker.as_ref().map(|a| &a.kind),
                    Some(PickerKind::Workdir { .. })
                ) {
                    return self.submit_workdir();
                }
                self.picker = None;
                self.close_launcher();
                self.input_mode = InputMode::Normal;
                None
            }
        }
    }

    // =============================================================================
    // The hosts panel
    // =============================================================================

    /// Scroll keys for the message log. Reading, not editing, so the bindings
    /// are the pager ones the hosts panel's connection log already uses —
    /// `j`/`k`, the arrows, the page keys, `g`/`G` — and everything else is
    /// swallowed rather than reaching the list underneath.
    fn handle_message_log_key(&mut self, key: KeyEvent) {
        let Some(view) = self.message_view.as_mut() else {
            return;
        };
        // The draw clamps against the live line count; a page keeps one line of
        // overlap, so paging never steps over a line unread.
        let page = view.rows.saturating_sub(1).max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_message_log(),
            KeyCode::Down | KeyCode::Char('j') => view.scroll = view.scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => view.scroll = view.scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char('f') => {
                view.scroll = view.scroll.saturating_add(page)
            }
            KeyCode::PageUp | KeyCode::Char('b') => view.scroll = view.scroll.saturating_sub(page),
            KeyCode::Char('g') | KeyCode::Home => view.scroll = 0,
            // Clamped down to the real last page by the draw, which knows the
            // line count and has to re-clamp every frame anyway.
            KeyCode::Char('G') | KeyCode::End => view.scroll = usize::MAX,
            _ => {}
        }
    }

    fn handle_help_key(&mut self, key: KeyEvent) -> Option<Action> {
        let page = self.help_rows.saturating_sub(1).max(1);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                self.help_scroll = self.help_scroll.saturating_add(1)
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.help_scroll = self.help_scroll.saturating_sub(1)
            }
            KeyCode::PageDown | KeyCode::Char('f') => {
                self.help_scroll = self.help_scroll.saturating_add(page)
            }
            KeyCode::PageUp | KeyCode::Char('b') => {
                self.help_scroll = self.help_scroll.saturating_sub(page)
            }
            KeyCode::Home | KeyCode::Char('g') => self.help_scroll = 0,
            KeyCode::End | KeyCode::Char('G') => self.help_scroll = usize::MAX,
            // Preserve dismissal by other keys without dispatching them to the
            // underlying session list.
            _ => self.input_mode = InputMode::Normal,
        }
        None
    }

    fn handle_confirmation_key(&mut self, key: KeyEvent) -> Option<Action> {
        use super::{ConfirmAction, confirm::Decision};
        let decision = self.confirmation.as_mut()?.handle_key(key)?;
        let payload = self.confirmation.take()?.payload?;
        if decision == Decision::Reject {
            if let ConfirmAction::Run(Action::VcsRun(push)) = payload {
                self.cancel_vcs_push(push);
            }
            // Dropping GrantConsent's sender is the backend's refusal signal.
            return None;
        }
        match payload {
            ConfirmAction::Run(action) => return self.confirmed_session_action(action),
            ConfirmAction::RemoveHost(host) => self.remove_confirmed_host(&host),
            ConfirmAction::ResetPreferences => self.reset_all_prefs(),
            ConfirmAction::DeleteForward { host, rule } => {
                self.delete_confirmed_forward(&host, &rule)
            }
        }
        None
    }
}
