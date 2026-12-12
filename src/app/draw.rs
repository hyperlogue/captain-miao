//! Every render pass the dashboard makes.
//!
//! [`App::draw`] is the single entry point, called once per frame from the
//! event loop; everything else is a `draw_*` for one region or overlay. Layout
//! forks early on width — [`App::draw_wide_body`] versus
//! [`App::draw_narrow_body`] — and the current [`InputMode`] decides which
//! overlay, if any, is painted over the result.
//!
//! **Read-mostly, and that is what keeps it testable.** These methods take
//! `&self` wherever they can; the `&mut self` ones exist for render-side caches
//! (parsed preview lines, logo placements, the last table rect the mouse
//! handler needs) and never for dashboard state. Anything a draw wants to know
//! is already on `App` by the time the frame starts — a draw never reads a file,
//! reaches a host, or asks the terminal a question.
//!
//! Two rules from elsewhere land in this file. Bindings are rendered through
//! `keys_for`/`primary_key`, never spelled literally, so a user's remap shows
//! through without touching this module. And an affordance the backend cannot
//! support is *hidden*, not drawn as a key that only errors — which is why so
//! many of these functions take a `Capabilities` or ask
//! `AgentKind::capabilities()` before emitting a hint.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::{
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, BorderType, Borders, Cell, HighlightSpacing, Padding, Paragraph, Row, Table, Wrap,
    },
};

use crate::backend::VitalsView;
use crate::config;
use crate::state::{HostId, LauncherState, SessionStatus};

use super::format::{
    ELAPSED_MAX_WIDTH, ICON_COL_WIDTH, ICON_SLOT_WIDTH, OVERRIDE_COL_WIDTH, ansi_to_lines,
    bar_segments, bar_style, centered_rect, clear_overlay, context_pressure_style, dir_icon_width,
    elapsed_line, fade_style, format_context_detail, format_elapsed, format_tokens, hint_badge,
    hint_pair, last_prompt_text, model_color, model_detail_label, override_indicator_spans, pill,
    session_display_name, truncate_str,
};
use super::keymap::Command;
use super::{App, HostTally, InputMode, PickerKind, split_worktree};

impl App {
    // =============================================================================
    // The frame, and the two body layouts
    // =============================================================================

    pub(super) fn draw(&mut self, frame: &mut ratatui::Frame) {
        let footer_h: u16 = 1;
        // The header is a borderless single-row zellij-style ribbon plus one
        // blank padding row beneath it, so it sits clear of the Sessions panel
        // title below (which the ribbon's first pill lines up with).
        let [header, body, footer_rect] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(footer_h),
        ])
        .areas(frame.area());

        // At or below `narrow_max_width` the side-by-side layout can't breathe,
        // so we stack the panels vertically (session list → detail → preview)
        // with a trimmed table and a compact detail panel instead.
        let cfg = config::get();
        let panels = &cfg.ui.panels;
        let narrow = body.width <= panels.narrow_max_width;

        // One-shot auto-hide: on the first draw we pick defaults based on the
        // initial viewport. After that, the user's toggle is the only source
        // of truth — viewport changes never flip visibility.
        if !self.panels_initialized {
            self.preview_visible = body.height >= panels.preview_auto_min_height;
            // In the vertical stack the detail panel doesn't steal width from
            // the table, so it defaults visible regardless of the wide-mode
            // width gate.
            self.detail_visible = narrow || frame.area().width >= panels.detail_auto_min_width;
            self.panels_initialized = true;
        }
        // The canonical copy: `draw_table`/`draw_detail` and the mouse
        // hit-testing in `keys.rs` all read it from here rather than being
        // handed it, so a third body layout cannot pass the wrong literal.
        self.narrow_layout = narrow;

        self.draw_header(frame, header);
        self.draw_footer(frame, footer_rect);

        if narrow {
            self.draw_narrow_body(frame, body);
        } else {
            self.draw_wide_body(frame, body);
        }

        if self.input_mode == InputMode::Picker
            && let Some(active) = &self.picker
        {
            if matches!(active.kind, PickerKind::Workdir { .. }) {
                self.draw_launcher(frame, body);
            } else {
                active.picker.draw(frame, body);
            }
        }
        self.draw_launch_options(frame, body);
        if self.input_mode == InputMode::Help {
            self.draw_help(frame, frame.area());
        }
        if self.input_mode == InputMode::DirEdit {
            self.draw_dir_edit(frame, frame.area());
        }
        if self.input_mode == InputMode::HostEdit {
            self.draw_host_edit(frame, frame.area());
        }
        if self.session_detail && self.input_mode == InputMode::Normal {
            self.draw_session_detail(frame, frame.area());
        }
        if self.input_mode == InputMode::Messages {
            self.draw_message_log(frame, frame.area());
        }
        if self.input_mode == InputMode::Prefs {
            self.draw_prefs(frame, frame.area());
        }
        // Independent of `input_mode`: an attach freezes the loop for
        // its whole round trip, so this is the only feedback the keypress gets
        // until the window comes up.
        if self.attaching.is_some() {
            self.draw_attaching(frame, frame.area());
        }
        self.draw_notifications(frame, body);
        if let Some(confirmation) = self.confirmation.as_mut() {
            confirmation.draw(frame, frame.area());
        }
        self.draw_upgrade_notices(frame, frame.area());
        // Resolve image cells only after every overlay has cleared/painted its
        // area, so images cannot leak over preferences, dialogs or notifications.
        self.agent_logos.collect(
            frame.buffer_mut(),
            if self.input_mode == InputMode::Picker {
                body
            } else {
                self.last_table_rect.unwrap_or_default()
            },
        );
    }

    /// The "Attaching…" overlay shown while an attach is in flight.
    ///
    /// `Enter` on a detached row plans the attach, spawns a window and waits on
    /// the terminal backend — all inline in the run loop, so nothing repaints
    /// until it returns. Without this the keypress looked ignored and the user
    /// pressed `Enter` again (§9). Painted by the pre-action frame, cleared when
    /// the attach returns.
    fn draw_attaching(&self, frame: &mut ratatui::Frame, area: Rect) {
        let Some(session) = self.attaching.as_deref() else {
            return;
        };
        // Sized to the message, not to a percentage of the viewport: it is two
        // short lines, so a proportional box would be mostly empty on a tall
        // terminal and clip its own content on a short one.
        let title = format!("Attaching to {session}…");
        let width = (title.chars().count() as u16 + 6).clamp(20, area.width.max(20));
        let height: u16 = 5;
        if area.width < width || area.height < height {
            return;
        }
        let popup = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        clear_overlay(frame, popup);
        let cfg = config::get();
        let ui = &cfg.colors.ui;
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ui.title_fg))
            .title(Span::styled(" Attaching ", Style::default().bold()));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(title, Style::default().fg(ui.title_fg).bold())),
            Line::from(Span::styled(
                "opening the session window",
                Style::default().add_modifier(Modifier::DIM),
            )),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: false }),
            inner,
        );
    }

    /// The default wide layout: an optional preview panel across the bottom, and
    /// the detail panel occupying the right column of the remaining top area.
    fn draw_wide_body(&mut self, frame: &mut ratatui::Frame, body: Rect) {
        let (top_area, preview_area) = if self.preview_visible {
            // Preview chrome eats 4 rows: top border, top padding, bottom
            // padding, bottom border. We need at least one content row on top.
            let min_preview: u16 = 6;
            let max_preview = body.height.saturating_sub(5).max(min_preview);
            if self.preview_height == 0 {
                self.preview_height = body.height / 2;
            }
            self.preview_height = self.preview_height.clamp(min_preview, max_preview);
            let table_h = body.height.saturating_sub(self.preview_height);
            let [top, prev] = Layout::vertical([
                Constraint::Length(table_h),
                Constraint::Length(self.preview_height),
            ])
            .areas(body);
            (top, Some(prev))
        } else {
            self.last_preview_rect = None;
            (body, None)
        };

        // Detail occupies the right column of top_area when visible.
        if self.detail_visible {
            let min_detail: u16 = 20;
            let min_table: u16 = 30;
            let max_detail = top_area.width.saturating_sub(min_table).max(min_detail);
            self.detail_width = self.detail_width.clamp(min_detail, max_detail);
            let [table_area, detail_area] =
                Layout::horizontal([Constraint::Min(30), Constraint::Length(self.detail_width)])
                    .areas(top_area);
            self.draw_table(frame, table_area);
            self.draw_detail(frame, detail_area);
            // Search mode focuses the eye on the session names: dim the whole
            // detail panel alongside the table's non-name columns.
            if self.input_mode == InputMode::Search {
                frame
                    .buffer_mut()
                    .set_style(detail_area, Style::default().add_modifier(Modifier::DIM));
            }
        } else {
            self.last_detail_rect = None;
            self.draw_table(frame, top_area);
        }

        if let Some(prev) = preview_area {
            self.draw_preview(frame, prev);
            if self.input_mode == InputMode::Search {
                frame
                    .buffer_mut()
                    .set_style(prev, Style::default().add_modifier(Modifier::DIM));
            }
        }
    }

    /// The narrow layout: session list, detail, and preview stacked vertically.
    /// The detail panel is as tall as its fields. The preview takes whatever is
    /// left and is dropped entirely when the viewport is too short to spare it.
    fn draw_narrow_body(&mut self, frame: &mut ratatui::Frame, body: Rect) {
        // Keep the session list usable before spending rows on the preview.
        const TABLE_MIN: u16 = 6;
        // Preview chrome (top/bottom border + vertical padding = 4) + 2 content rows.
        const PREVIEW_MIN: u16 = 6;
        // The border around the compact detail.
        const DETAIL_CHROME: u16 = 2;

        let detail_h = if self.detail_visible {
            // Agent, model, the checkout, and any recovery lines. A short
            // viewport clips this from the bottom, so the diagnosis stays and
            // the checkout is what gets cut. The table keeps TABLE_MIN when
            // the body can spare it.
            let content = self.narrow_detail_lines().len() as u16;
            let wanted = content.saturating_add(DETAIL_CHROME);
            let room = body.height.saturating_sub(TABLE_MIN);
            if room == 0 {
                wanted.min(body.height)
            } else {
                wanted.min(room).min(body.height)
            }
        } else {
            0
        };
        let rest = body.height.saturating_sub(detail_h);
        // Preview is dynamic-height and simply disappears when the viewport
        // can't spare room for both a usable table and a usable preview.
        let show_preview = self.preview_visible && rest >= TABLE_MIN + PREVIEW_MIN;
        let preview_h = if show_preview {
            let want = if self.preview_height == 0 {
                rest / 2
            } else {
                self.preview_height
            };
            want.clamp(PREVIEW_MIN, rest.saturating_sub(TABLE_MIN))
        } else {
            0
        };

        let [table_area, detail_area, preview_area] = Layout::vertical([
            Constraint::Min(TABLE_MIN),
            Constraint::Length(detail_h),
            Constraint::Length(preview_h),
        ])
        .areas(body);

        self.draw_table(frame, table_area);

        if detail_h > 0 {
            self.draw_detail(frame, detail_area);
            if self.input_mode == InputMode::Search {
                frame
                    .buffer_mut()
                    .set_style(detail_area, Style::default().add_modifier(Modifier::DIM));
            }
        } else {
            self.last_detail_rect = None;
        }

        if preview_h > 0 {
            self.draw_preview(frame, preview_area);
            if self.input_mode == InputMode::Search {
                frame
                    .buffer_mut()
                    .set_style(preview_area, Style::default().add_modifier(Modifier::DIM));
            }
        } else {
            self.last_preview_rect = None;
        }
    }

    // =============================================================================
    // Overlays: directory marks, hosts, confirm
    // =============================================================================

    fn vcs_detail_lines(&self, host: &crate::state::HostId, cwd: &str) -> Vec<Line<'static>> {
        let ui = &config::get().colors.ui;
        let dim = Style::default().add_modifier(Modifier::DIM);
        let view = self
            .vcs
            .get(&(host.clone(), cwd.to_string()))
            .map(|slot| &slot.view);
        match view {
            Some(super::VcsView::Snapshot(snap))
                if snap.outcome == cm_core::vcs::VcsOutcome::Ready =>
            {
                vcs_ready_lines(snap, ui)
            }
            Some(super::VcsView::Snapshot(snap)) => {
                vec![vcs_field(
                    "Vcs",
                    &vcs_outcome_label(snap),
                    vcs_outcome_style(snap, ui),
                )]
            }
            Some(super::VcsView::Unavailable) => vec![vcs_field("Vcs", "n/a", dim)],
            _ => vec![vcs_field(
                "Vcs",
                &format!("{} reading…", vitals_spinner_glyph()),
                dim,
            )],
        }
    }

    /// True while the selected row's version-control line is still a spinner.
    /// The run loop redraws on each frame of that spinner and otherwise not.
    pub(super) fn vcs_spinner_phase(&self) -> Option<usize> {
        if !self.detail_visible {
            return None;
        }
        let session = self.selected_session_ref()?;
        let loading = match self.vcs.get(&(session.host.clone(), session.cwd.clone())) {
            Some(slot) => matches!(slot.view, super::VcsView::Loading),
            None => true,
        };
        if !loading {
            return None;
        }
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Some(vitals_spinner_frame(since_epoch))
    }

    // =============================================================================
    // The header
    // =============================================================================

    fn draw_header(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.logo.rect = None;
        self.logo.cat_track = None;
        if area.is_empty() {
            return;
        }
        let total = self.sessions.len();
        let noun = if total == 1 { "session" } else { "sessions" };
        let cfg = config::get();
        let ui = &cfg.colors.ui;

        // The header area is two rows: the bar itself plus a blank padding row
        // beneath it (the gap off the Sessions panel). The flat bar background
        // paints only the top row so the padding stays a true gap, not a
        // two-row-tall block.
        let bar = Rect { height: 1, ..area };

        // Left cluster: the paw logo, then the brand as a highlighted pill (the
        // header's call-out, mirroring the footer's key pills), then the
        // (search-independent) session count as flat text on the shared bar
        // background. The active name filter rides the Sessions panel label
        // instead, so the header stays a stable count regardless of search.
        //
        // Logo: two cells. With kitty graphics we reserve blank, bar-coloured
        // cells and overlay the PNG paw after the frame flushes
        // (`render_logo_graphics`); without, we draw the `🐾` emoji in the same
        // width — so the layout and the click hit-test are identical either way.
        let logo_w = super::logo::LOGO_CELLS.0;
        let mut left: Vec<Span> = Vec::with_capacity(6);
        // One cell of left padding so the paw isn't jammed against the edge.
        left.push(Span::styled(" ", bar_style()));
        let logo_x = bar.x + 1;
        if self.logo.caps.is_some() {
            left.push(Span::styled(" ".repeat(logo_w as usize), bar_style()));
        } else {
            left.push(Span::raw("🐾"));
        }
        left.push(Span::raw(" "));
        self.logo.rect = Some(Rect {
            x: logo_x,
            y: bar.y,
            width: logo_w,
            height: 1,
        });
        // The blank padding row beneath the bar is the cat's walking track (full
        // width, one cell tall) — empty, so the cat never collides with text.
        self.logo.cat_track = (area.height >= 2).then_some(Rect {
            x: area.x,
            y: bar.y + 1,
            width: area.width,
            height: 1,
        });
        left.extend(pill(vec![Span::styled(
            "captain-miao",
            Style::default().fg(ui.title_fg).bold(),
        )]));
        left.extend(bar_segments(vec![vec![Span::styled(
            format!("{total} {noun}"),
            Style::default().add_modifier(Modifier::DIM),
        )]]));

        // Right cluster: session layout and default new-session backend, then
        // the host cluster — default host, then the ☁ tally beside
        // it, since both answer "which machines am I working across" and read as
        // one group — and finally the keep-awake ☕ indicator when sleep is
        // actively being inhibited. Flat text on the bar, with a trailing space
        // so it clears the terminal edge.
        let mut right_segs: Vec<Vec<Span<'static>>> = Vec::new();
        // The layout indicator names a *choice*; on a backend that has only one
        // arrangement (tmux — a tab per session either way) it would report state
        // the user can't change, so it is hidden.
        if self.capabilities.layout_is_a_choice() {
            right_segs.push(vec![
                Span::styled("Layout: ", Style::default().add_modifier(Modifier::DIM)),
                Span::styled(
                    self.sessions_layout.label(),
                    Style::default().fg(ui.title_fg),
                ),
            ]);
        }
        right_segs.push(vec![
            Span::styled(
                "Default agent: ",
                Style::default().add_modifier(Modifier::DIM),
            ),
            Span::styled(
                self.new_session_agent.label(),
                Style::default().fg(ui.title_fg),
            ),
        ]);
        // The host cluster — the ☁️ tally, then the default host — appears only
        // once there's a choice to make. Both hang off the *same* emptiness
        // check, so a zero-remote user sees neither: naming a default host is
        // meaningless when localhost is the only one. The tally leads because it
        // is the alarm: a number *appearing* there is what should catch the eye,
        // and the default host beside it is the steady-state label.
        let tally = self.remote_host_tally();
        if !tally.is_empty() {
            let host = self.default_host_or_local();
            // Lit unless a host is mid-dial and this is the blink's dark half.
            right_segs.push(host_tally_spans(
                &tally,
                ui,
                self.connect_blink_phase().unwrap_or(true),
            ));
            right_segs.push(vec![
                Span::styled(
                    "Default host: ",
                    Style::default().add_modifier(Modifier::DIM),
                ),
                Span::styled(
                    format!("{} {}", self.host_icon(&host), host.0),
                    Style::default().fg(ui.title_fg),
                ),
            ]);
        }
        if self.sleep_inhibitor.is_active() {
            right_segs.push(vec![Span::styled(
                "\u{2615}",
                Style::default()
                    .fg(ui.attention_fg)
                    .add_modifier(Modifier::BOLD),
            )]);
        }
        let mut right = bar_segments(right_segs);
        right.push(Span::raw(" "));

        // The left paragraph fills the whole row with the flat bar background and
        // paints the left cluster on top; the right paragraph renders on top
        // *without* a base fill, so it can't clobber the left pill's highlight,
        // and its flat spans inherit the bar background already laid down.
        frame.render_widget(Paragraph::new(Line::from(left)).style(bar_style()), bar);
        frame.render_widget(
            Paragraph::new(Line::from(right)).alignment(Alignment::Right),
            bar,
        );
    }

    /// The header ☁️'s blink phase right now: `Some(lit)` while any host is
    /// still dialing, `None` when none is — which is also the run loop's
    /// "nothing to animate" signal, so an idle dashboard keeps drawing no frames
    /// at all.
    ///
    /// The blink is client-driven rather than `SLOW_BLINK`: the attribute is a
    /// terminal's option to ignore (and the multiplexers in the middle another
    /// chance to drop it), and this indicator has to survive all of them.
    pub(super) fn connect_blink_phase(&self) -> Option<bool> {
        if self.remote_host_tally().connecting == 0 {
            return None;
        }
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Some(connect_blink_lit(since_epoch))
    }

    /// The utilisation spinner's frame right now, or `None` when nothing is
    /// waiting on a reading — the run loop's "nothing to animate" signal, on the
    /// same terms as [`connect_blink_phase`]. `None` whenever the hosts panel is
    /// shut or covered by the connection log, since only its rows draw the
    /// spinner and a dashboard nobody is looking at must still cost no frames.
    ///
    /// [`connect_blink_phase`]: App::connect_blink_phase
    pub(super) fn vitals_spinner_phase(&self) -> Option<usize> {
        let showing_rows = self.host_edit.as_ref().is_some_and(|s| {
            s.log_view.is_none()
                && s.forward_view.is_none()
                && !matches!(s.view, super::host_edit::HostView::Help { .. })
        });
        if !showing_rows
            || !self
                .backends
                .iter()
                .any(|b| matches!(b.vitals(), Some(VitalsView::Loading)))
        {
            return None;
        }
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Some(vitals_spinner_frame(since_epoch))
    }

    // =============================================================================
    // The detail panel
    // =============================================================================

    pub(super) fn detail_error(&self, now: u64) -> Option<&str> {
        const MAX_ERROR_AGE_SECS: u64 = 5 * 60;
        if !self.detail_visible || self.narrow_layout {
            return None;
        }
        let s = self.selected_session_ref()?;
        let error = s.last_error.as_deref()?;
        if now.saturating_sub(s.last_error_at.unwrap_or(s.updated_at)) >= MAX_ERROR_AGE_SECS
            || matches!(&s.cleanup, Some(crate::state::CleanupStatus::Failed { message }) if message == error)
        {
            return None;
        }
        Some(error)
    }

    fn draw_detail(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let narrow = self.narrow_layout;
        self.last_detail_rect = Some(area);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Detail ", Style::default().bold()));
        if self
            .selected_session_ref()
            .is_some_and(|s| self.index_of(s).live_session_id(s).is_some())
            && let Some(key) = self.keymap.primary_key(Command::CopySessionId)
        {
            block = block.title_bottom(format!(" {key}: copy full ID "));
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let Some(s) = self.selected_session_ref() else {
            let msg = Paragraph::new(Text::styled(
                "(no session selected)",
                Style::default().add_modifier(Modifier::DIM),
            ));
            frame.render_widget(msg, inner);
            return;
        };

        // The narrow stack drops the table's context and updated columns, so
        // agent and model stay here, then the checkout. Recovery lines are
        // drawn above the checkout: a short viewport clips from the bottom.
        if narrow {
            let lines = self.narrow_detail_lines();
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            return;
        }

        let model = model_detail_label(s.model.as_deref(), s.effort.as_deref());
        let model_style = s
            .model
            .as_deref()
            .map(|id| Style::default().fg(model_color(id)))
            .unwrap_or_default();
        let diagnostics = super::diagnostics::session_diagnostics(
            s,
            self.backend_for(&s.host)
                .map_or(crate::backend::ConnState::Disconnected, |b| b.conn_state()),
            &self.keymap,
        );
        let diagnostic_lines = || {
            diagnostics
                .iter()
                .map(|d| {
                    Line::from(vec![
                        Span::styled(format!("{:<9}", d.label), Style::default().dim()),
                        Span::styled(
                            d.message.clone(),
                            if d.attention {
                                Style::default().fg(config::get().colors.ui.attention_fg)
                            } else {
                                Style::default().dim()
                            },
                        ),
                    ])
                })
                .collect::<Vec<_>>()
        };

        let label = |k: &'static str| {
            Span::styled(
                format!("{k:<9}"),
                Style::default().add_modifier(Modifier::DIM),
            )
        };

        let name = session_display_name(s, self.index_of(s), &self.random_names);
        let status_text = match (&s.status, &s.last_tool) {
            (SessionStatus::Active, Some(tool)) => format!("{} ({tool})", s.status_label()),
            _ => s.status_label().to_string(),
        };
        let cfg = config::get();
        let ui = &cfg.colors.ui;
        let status_fg = super::format::status_fg(&s.status, self.is_follow_up(&super::flag_key(s)));
        let live_sid = self.index_of(s).live_session_id(s);
        let sid = live_sid.unwrap_or("—").to_string();
        // A worktree row's cwd ends in `.claude/worktrees/<name>`, so the name is
        // already here — as the tail of a path that wraps over three lines in the
        // default 36-column panel, which is where the eye goes last. Lift it onto
        // a field of its own so "which checkout" is read rather than parsed.
        //
        // `Dir` keeps the whole cwd regardless: it is the field you copy into a
        // `cd`, and a path with its tail lopped off is not a path. The repetition
        // is the point — a derived field that contradicted the path above it
        // would be the bug.
        //
        // Outside a worktree there is no line at all rather than an empty one, so
        // its presence is itself the answer to "is this session in a worktree".
        let cwd = self.shorten_path(&s.cwd).into_owned();
        let worktree = split_worktree(&s.cwd)
            .1
            .map(|name| Line::from(vec![label("Worktree"), Span::raw(name.to_string())]));
        let prompt = s
            .last_prompt
            .as_deref()
            .map(last_prompt_text)
            .unwrap_or("—");

        let name_style = Style::default().add_modifier(Modifier::BOLD);
        let mut lines: Vec<Line> = vec![
            Line::from(vec![label("Name"), Span::styled(name, name_style)]),
            Line::from(vec![label("Agent"), Span::raw(s.agent_label())]),
            Line::from(vec![label("Model"), Span::styled(model, model_style)]),
            Line::from(vec![
                label("Status"),
                Span::styled(status_text, Style::default().fg(status_fg)),
            ]),
            Line::from(vec![label("Session"), Span::raw(sid)]),
        ];
        if s.needs_restart {
            lines.push(Line::from(vec![
                label("Backend"),
                Span::styled(
                    "Previous backend; restart to move it",
                    Style::default().add_modifier(Modifier::DIM),
                ),
            ]));
        }
        lines.extend([Line::from(vec![
            label("PID"),
            Span::raw(
                s.child_pid
                    .map_or_else(|| "—".to_string(), |p| p.to_string()),
            ),
        ])]);
        lines.extend(diagnostic_lines());
        lines.push(Line::from(vec![label("Dir"), Span::raw(cwd)]));
        lines.extend(worktree);
        lines.extend(self.vcs_detail_lines(&s.host, &s.cwd));

        if let Some(err) = self.detail_error(LauncherState::now()) {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Last error",
                Style::default().fg(ui.error_fg).add_modifier(Modifier::DIM),
            )));
            lines.push(Line::from(Span::styled(
                err.to_string(),
                Style::default().fg(ui.error_fg),
            )));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Last prompt",
            Style::default().add_modifier(Modifier::DIM),
        )));
        lines.push(Line::from(prompt.to_string()));

        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    /// Compact detail for the vertical stack: agent, model, then the checkout.
    /// Attention diagnostics sit above the checkout so a short viewport clips
    /// the checkout rather than the recovery hint.
    fn narrow_detail_lines(&self) -> Vec<Line<'static>> {
        let Some(s) = self.selected_session_ref() else {
            return vec![Line::from(Span::styled(
                "(no session selected)",
                Style::default().add_modifier(Modifier::DIM),
            ))];
        };
        let label = |k: &'static str| {
            Span::styled(
                format!("{k:<9}"),
                Style::default().add_modifier(Modifier::DIM),
            )
        };
        let model = model_detail_label(s.model.as_deref(), s.effort.as_deref());
        let model_style = s
            .model
            .as_deref()
            .map(|id| Style::default().fg(model_color(id)))
            .unwrap_or_default();
        let mut lines = vec![
            Line::from(vec![label("Agent"), Span::raw(s.agent_label())]),
            Line::from(vec![label("Model"), Span::styled(model, model_style)]),
        ];
        let diagnostics = super::diagnostics::session_diagnostics(
            s,
            self.backend_for(&s.host)
                .map_or(crate::backend::ConnState::Disconnected, |b| b.conn_state()),
            &self.keymap,
        );
        if diagnostics.iter().any(|d| d.attention) {
            let ui = &config::get().colors.ui;
            lines.extend(diagnostics.iter().map(|d| {
                Line::from(vec![
                    Span::styled(format!("{:<9}", d.label), Style::default().dim()),
                    Span::styled(
                        d.message.clone(),
                        if d.attention {
                            Style::default().fg(ui.attention_fg)
                        } else {
                            Style::default().dim()
                        },
                    ),
                ])
            }));
        }
        lines.extend(self.vcs_detail_lines(&s.host, &s.cwd));
        lines
    }

    /// Pid with window and tab, terminfo, context, updated, and the first
    /// prompt. The side panel shows only the pid; `Space t s` opens the rest.
    fn session_record_lines(&self, width: usize) -> Vec<Line<'static>> {
        let Some(s) = self.selected_session_ref() else {
            return vec![Line::from(Span::styled(
                "(no session selected)",
                Style::default().add_modifier(Modifier::DIM),
            ))];
        };
        let ui = &config::get().colors.ui;
        let label = |k: &'static str| {
            Span::styled(
                format!("{k:<9}"),
                Style::default().add_modifier(Modifier::DIM),
            )
        };
        let child = s
            .child_pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "—".to_string());
        // Resolve through the binding so this shows the real local window even
        // when the launcher self-reports none (dashboard-spawned /
        // remote-attached sessions). A foreign-terminal row has no window here.
        let window = if let Some(identity) = self.foreign_terminal(s) {
            format!("in {identity}")
        } else if let Some(w) = self.window_id_for_session(s) {
            w.to_string()
        } else if self.detached_kind(s) == Some(super::format::Detached::HeldElsewhere) {
            // No window here, but the host says the pty has a client. A bare
            // `—` would read as "nowhere", which is the case this isn't.
            "elsewhere".to_string()
        } else {
            "—".to_string()
        };
        let tab = s
            .tab_id
            .as_ref()
            .map(|t| t.to_string())
            .unwrap_or_else(|| "—".to_string());
        // The terminfo the session renders against. Interesting mostly for a
        // pooled row, where the pool froze it at the first attach. Matching
        // this dashboard's own `TERM` says nothing, so it draws dim; a value
        // that differs stays bright. No yellow: a mismatch is usually benign.
        let terminfo = match s.terminfo.as_deref() {
            Some(t) if Some(t) == self.terminfo.as_deref() => {
                Span::styled(t.to_string(), Style::default().add_modifier(Modifier::DIM))
            }
            Some(t) => Span::raw(t.to_string()),
            None => Span::raw("—"),
        };
        // When it isn't ours, name what this terminal is. That is the name to
        // install on the host, whichever way the difference arose.
        let terminfo_mismatch = self
            .terminfo
            .as_deref()
            .filter(|ours| s.terminfo.is_some() && s.terminfo.as_deref() != Some(*ours))
            .map(|ours| {
                Line::from(vec![
                    label(""),
                    Span::styled(
                        format!("not yours ({ours})"),
                        Style::default().fg(ui.attention_fg),
                    ),
                ])
            });
        // `—` means no number yet. A backend that will never have one says
        // `n/a`, so the field doesn't read as a session stalled before its
        // first reply.
        let ctx_tokens = s.context_tokens;
        let ctx = match (ctx_tokens, s.agent.capabilities().context_tokens) {
            (Some(t), _) => format_context_detail(t, s.context_window),
            (None, true) => "—".to_string(),
            (None, false) => "n/a".to_string(),
        };
        let ctx_style = ctx_tokens
            .map(|t| context_pressure_style(t, s.context_window))
            .unwrap_or_default();
        let elapsed = format_elapsed(LauncherState::now().saturating_sub(s.updated_at));
        // One line. A newline in a span doesn't wrap, it breaks the row, and a
        // control character would be executed by the terminal.
        let first = crate::backend::host_text_safe(s.first_prompt.as_deref().unwrap_or("—"));
        let first_prompt = truncate_str(&first.replace(['\n', '\r'], " "), width.max(1));

        let mut lines = vec![
            Line::from(vec![
                label("PID"),
                Span::raw(format!("{child} (win {window}, tab {tab})")),
            ]),
            Line::from(vec![label("Terminfo"), terminfo]),
        ];
        lines.extend(terminfo_mismatch);
        lines.extend([
            Line::from(vec![label("Context"), Span::styled(ctx, ctx_style)]),
            Line::from(vec![label("Updated"), Span::raw(format!("{elapsed} ago"))]),
            Line::from(""),
            Line::from(Span::styled(
                "First prompt",
                Style::default().add_modifier(Modifier::DIM),
            )),
            Line::from(first_prompt),
        ]);
        lines
    }

    /// The session record. Scroll is clamped here because only a render knows
    /// how many rows the popup has.
    fn draw_session_detail(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let popup = centered_rect(64, 60, area);
        clear_overlay(frame, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(Span::styled(" Session ", Style::default().bold()));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let lines = self.session_record_lines(inner.width as usize);
        let rows = inner.height as usize;
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let max_scroll = paragraph.line_count(inner.width).saturating_sub(rows);
        self.session_detail_scroll = self.session_detail_scroll.min(max_scroll);
        frame.render_widget(
            paragraph.scroll((self.session_detail_scroll.min(u16::MAX as usize) as u16, 0)),
            inner,
        );
    }

    /// The same host/workdir slots for pending and confirmed sessions. Host
    /// glyphs align right and directory glyphs left, keeping the pair together
    /// without shifting columns when a glyph is absent or a custom mark is wide.
    /// Foreign terminal instances are identified in the detail panel, not here.
    fn session_icon_line(&self, host: &HostId, cwd: &str, show_host: bool) -> Line<'static> {
        let mut spans = Vec::new();
        if show_host {
            let on_this_machine = self.backends.first().is_some_and(|b| b.host_id() == *host);
            let glyph = (!on_this_machine).then(|| self.host_icon(host));
            let width = glyph.as_deref().map_or(0, dir_icon_width);
            spans.push(Span::raw(" ".repeat(ICON_SLOT_WIDTH - width)));
            if let Some(glyph) = glyph {
                spans.push(Span::raw(glyph));
            }
        }
        let (icon, color, _) = self.effective_dir_mark(cwd);
        let width = dir_icon_width(&icon);
        spans.push(Span::styled(icon, Style::default().fg(color)));
        spans.push(Span::raw(" ".repeat(ICON_SLOT_WIDTH - width)));
        Line::from(spans)
    }

    // =============================================================================
    // The session table
    // =============================================================================

    fn draw_table(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let narrow = self.narrow_layout;
        self.last_table_rect = Some(area);
        // Chrome above the data rows is the top rule + the table header (2
        // rows); there's no bottom border to subtract now.
        let pending_count = self.launches.visible(&self.sessions).len();
        let visible_rows = area.height.saturating_sub(2) as usize;
        let total_visible = self.visible_len() + pending_count;
        let has_overflow = total_visible > visible_rows;

        // Re-clamp the scroll offset to the last full page. ratatui's Table only
        // ever scrolls the offset *down* to keep the selected row visible and
        // never back up to reclaim blank space (`visible_rows` in
        // ratatui-widgets: `start = min(offset, selected)` + a scroll-down loop,
        // no scroll-up-to-fill). So a transient panel *shrink* — e.g. the small
        // intermediate height a zellij detach/attach delivers — pushes the offset
        // down to hold the selection in view, and when the panel grows back the
        // offset stays stranded, scrolling the top rows out of sight while the
        // header still counts every session (looks like "8 sessions" but only 6
        // rows drawn). Pinning it to `total - page` here lets those rows return
        // on the next frame without needing a selection move. Done before the
        // `visible` borrow below so the mutable `table_state` access doesn't
        // overlap it.
        let max_offset = total_visible.saturating_sub(visible_rows);
        if self.table_state.offset() > max_offset {
            *self.table_state.offset_mut() = max_offset;
        }

        let visible = self.visible_sessions();

        let cfg = config::get();
        let ui = &cfg.colors.ui;

        let title = {
            let mut spans = vec![Span::styled(" Sessions", Style::default().bold())];
            if pending_count > 0 {
                spans.push(Span::styled(
                    format!(" · {pending_count} starting"),
                    Style::default().fg(ui.header_fg),
                ));
            }
            // Surface the name filter on the panel label (moved here from the
            // header) so it sits next to the list it filters. It appears the
            // moment Search mode opens — showing the live buffer, even while
            // empty — and persists while an applied filter is active back in
            // Normal mode. The brackets and query text get a vibrant color so
            // they pop out; the fixed "filter by name" words are dimmed.
            let filter_query: Option<&str> = if self.input_mode == InputMode::Search {
                Some(self.search_input.text())
            } else {
                self.search_filter.as_deref().filter(|q| !q.is_empty())
            };
            if let Some(q) = filter_query {
                let bright = Style::default().fg(ui.attention_fg).bold();
                let dim = Style::default()
                    .fg(ui.attention_fg)
                    .add_modifier(Modifier::DIM);
                spans.push(Span::styled(" [", bright));
                spans.push(Span::styled("filter by name", dim));
                if !q.is_empty() {
                    spans.push(Span::styled(format!(" {q}"), bright));
                }
                spans.push(Span::styled("]", bright));
            }
            if has_overflow {
                spans.push(Span::styled(
                    format!(" ({total_visible}, showing {visible_rows})"),
                    Style::default().bold(),
                ));
            }
            spans.push(Span::raw(" "));
            Line::from(spans)
        };
        // The icon column's host half is a *layout* decision, not a content one:
        // reserved whenever the wide layout is up, whether or not any row has a
        // glyph for it today. Keying it on "are hosts federated / is any row
        // foreign" made the column — and every column right of it — move the
        // moment a host connected or a foreign row scrolled into view. The
        // narrow layout trims the table to status / workdir icon / name, so the
        // host half is dropped there along with the other extra columns; that is
        // a switch between two layouts, not a shift within one.
        let show_host = !narrow;
        let search_active = self.input_mode == InputMode::Search;
        // Names use the same maximum width and truncation before and after
        // confirmation, including when a narrow viewport clips the column.
        let name_col_max = cfg.ui.table.name_truncate as u16 + 10;

        // Indented past the override indicator the rows carry in this same cell,
        // so the header sits over the status labels rather than over the glyphs.
        let show_agent_logos = !narrow
            && cfg.ui.table.agent_logos
            && self.logo.caps.is_some_and(|s| s.w > 0 && s.h > 0);
        let status_header = format!("{}Status", " ".repeat(OVERRIDE_COL_WIDTH as usize));
        let mut labels = if narrow {
            vec![status_header, String::new(), "Name".into()]
        } else {
            vec![
                status_header,
                String::new(),
                "Name".into(),
                "Ctx".into(),
                "Last prompt".into(),
                "Updated".into(),
            ]
        };
        if show_agent_logos {
            labels.insert(3, String::new());
        }
        let header = Row::new(labels.into_iter().map(|label| {
            let alignment = if label == "Ctx" || label == "Updated" {
                Alignment::Right
            } else {
                Alignment::Left
            };
            Cell::from(Line::from(label).alignment(alignment))
        }))
        .style(Style::default().bold().fg(ui.header_fg));

        let now = LauncherState::now();

        // In search mode, dim every column except the Name column so the eye
        // lands on the titles being filtered. The row-level DIM below covers
        // all cells; the Name cell removes it to stay bright.
        let table_rows = self.ranked_table_rows();
        let mut rows: Vec<Row> = table_rows
            .iter()
            .map(|entry| match entry {
                super::launch::TableRow::Session(index) => {
                    let s = visible[*index];
                    let flags = self.flags_of(&super::flag_key(s));
                    let important = flags.pinned;
                    let follow_up = flags.follow_up;
                    // A row that lives in another terminal instance is visible but
                    // window-inert (D6). Dimming is the whole of the signal now —
                    // the detail panel names the instance for the selected row.
                    let foreign = self.foreign_terminal(s).is_some();
                    // Running on its host with no window on this screen (§9). It
                    // already sinks to its own sort tier; dimming says the same
                    // thing where the eye lands first, so a screenful of detached
                    // rows reads as background rather than as a list you're behind
                    // on. The override glyph alone was too quiet for that.
                    // …and *which* detached it is picks the glyph: nobody there, or
                    // another client holding it.
                    let detached_kind = self.detached_kind(s);
                    let detached = detached_kind.is_some();
                    let status_text = s.status_label();
                    let name = truncate_str(
                        &session_display_name(s, self.index_of(s), &self.random_names),
                        name_col_max as usize,
                    );

                    // The override indicator is the status cell's indent, not a
                    // column — see `override_indicator_spans`. It brings its own
                    // padding, so the status label always starts at the same offset.
                    let status_fg = super::format::status_fg(&s.status, follow_up);
                    let mut status_spans =
                        override_indicator_spans(follow_up, important, detached_kind);
                    status_spans.push(Span::styled(status_text, Style::default().fg(status_fg)));
                    if s.needs_restart {
                        status_spans.push(Span::styled(
                            NEEDS_RESTART_MARK,
                            Style::default().add_modifier(Modifier::DIM),
                        ));
                    }
                    let status_cell = Cell::from(Line::from(status_spans));
                    let name_cell = if search_active {
                        // Cancel the row-level DIM so the name column stays bright.
                        Cell::from(name).style(Style::default().remove_modifier(Modifier::DIM))
                    } else {
                        Cell::from(name)
                    };
                    let icon_cell = Cell::from(self.session_icon_line(&s.host, &s.cwd, show_host));
                    // The narrow layout keeps only status / workdir icon / name; the
                    // context, last-prompt and updated columns are dropped.
                    let mut row_cells = vec![status_cell, icon_cell, name_cell];
                    if show_agent_logos {
                        row_cells.push(super::agent_logos::cell(s.agent));
                    }
                    if !narrow {
                        let ctx_tokens = s.context_tokens;
                        // Blank is "no number yet". A backend that persists no
                        // context total at all (`AgentCapabilities::context_tokens`)
                        // would otherwise leave this column permanently blank and
                        // indistinguishable from a session still on its first turn —
                        // so it says `n/a`, dimmed.
                        let ctx = match (ctx_tokens, s.agent.capabilities().context_tokens) {
                            (Some(t), _) => format_tokens(t),
                            (None, true) => String::new(),
                            (None, false) => "n/a".to_string(),
                        };
                        let ctx_style = ctx_tokens
                            .map(|t| context_pressure_style(t, s.context_window))
                            .unwrap_or_else(|| Style::default().add_modifier(Modifier::DIM));
                        let last_prompt = s
                            .last_prompt
                            .as_deref()
                            .map(last_prompt_text)
                            .map(|p| p.replace('\n', " "))
                            .unwrap_or_default();
                        let elapsed = Cell::from(elapsed_line(now.saturating_sub(s.updated_at)));
                        row_cells.push(
                            Cell::from(Line::from(ctx).alignment(Alignment::Right))
                                .style(ctx_style),
                        );
                        row_cells.push(
                            Cell::from(last_prompt)
                                .style(Style::default().add_modifier(Modifier::DIM)),
                        );
                        row_cells.push(elapsed);
                    }
                    let row = Row::new(row_cells);
                    if search_active || foreign || detached {
                        row.style(Style::default().add_modifier(Modifier::DIM))
                    } else {
                        row
                    }
                }
                super::launch::TableRow::Launch(id) => {
                    let pending = self.launches.get(id).expect("rendered launch exists");
                    let request = &pending.request;
                    let mut status = override_indicator_spans(false, false, None);
                    status.push(Span::styled(
                        SessionStatus::Starting.label(),
                        Style::default()
                            .fg(super::format::status_fg(&SessionStatus::Starting, false)),
                    ));
                    let name = Cell::from(truncate_str("new-session", name_col_max as usize))
                        .style(Style::default().remove_modifier(Modifier::DIM));
                    let mut cells = vec![
                        Cell::from(Line::from(status)),
                        Cell::from(self.session_icon_line(
                            &request.window.host,
                            &request.window.cwd,
                            show_host,
                        )),
                        name,
                    ];
                    if show_agent_logos {
                        cells.push(super::agent_logos::cell(request.agent));
                    }
                    if !narrow {
                        let ctx = if request.agent.capabilities().context_tokens {
                            ""
                        } else {
                            "n/a"
                        };
                        cells.push(
                            Cell::from(Line::from(ctx).alignment(Alignment::Right))
                                .style(Style::default().add_modifier(Modifier::DIM)),
                        );
                        cells.push(
                            Cell::from("").style(Style::default().add_modifier(Modifier::DIM)),
                        );
                        cells.push(Cell::from(elapsed_line(
                            now.saturating_sub(pending.created_at),
                        )));
                    }
                    let row = Row::new(cells);
                    if search_active {
                        row.style(Style::default().add_modifier(Modifier::DIM))
                    } else {
                        row
                    }
                }
            })
            .collect();
        // Ratatui indexes the combined order; real-session commands retain
        // their existing indices while placeholders are selected by launch ID.
        let mut render_state = self.table_state;
        let selected = self.selected_table_row();
        render_state.select(
            table_rows
                .iter()
                .position(|row| Some(row) == selected.as_ref()),
        );

        // A host still dialing mirrors no sessions yet, so the table would
        // otherwise read as complete while rows are still on their way — worst
        // at startup, where an empty list looks like an answer. The line goes
        // *in the table*, where the missing rows will appear, rather than in the
        // panel title. It is chrome, not a session: dim, unselectable
        // (absent from the row hit map), and uncounted by
        // the title's total, so a full list simply clips it like any other
        // trailing row.
        if let Some(label) = connecting_row_label(&self.connecting_hosts()) {
            rows.push(
                Row::new(vec![
                    Cell::from(""),
                    Cell::from(""),
                    // The Name column: indented under the names it is standing
                    // in for. Trailing columns are simply absent — ratatui draws
                    // the cells a row has and leaves the rest blank.
                    Cell::from(label),
                ])
                .style(Style::default().add_modifier(Modifier::DIM)),
            );
        }

        // Status column fits the longest enum label (and the "Status" header
        // floor) — recomputed from `SessionStatus::ALL` so adding a variant
        // automatically resizes the column — behind the override indicator it
        // carries as an indent (`override_indicator_spans`, which emits exactly
        // that many cells).
        // …and, while any row is marked for a restart, by that mark.
        let restart_width = if self.sessions.iter().any(|s| s.needs_restart) {
            unicode_width::UnicodeWidthStr::width(NEEDS_RESTART_MARK) as u16
        } else {
            0
        };
        let status_width = (SessionStatus::max_label_width() as u16).max("Status".len() as u16)
            + OVERRIDE_COL_WIDTH
            + restart_width;

        // Status / context / elapsed are fixed-width (their content is
        // bounded), so they get hard `Length` constraints. Name and prompt
        // share the leftover space — name caps at the truncate width but
        // shrinks before status does on narrow viewports.
        let mut constraints = if narrow {
            // Status / icon stay fixed-width; the name column fills the rest and
            // the ratatui table clips it when it doesn't fit. The icon column is
            // the workdir slot alone here — no host half in this layout.
            vec![
                Constraint::Length(status_width),
                Constraint::Length(ICON_SLOT_WIDTH as u16),
                Constraint::Min(10),
            ]
        } else {
            vec![
                Constraint::Length(status_width),
                Constraint::Length(ICON_COL_WIDTH),
                // Name is a fixed max-width column (see `name_col_max`). Last
                // prompt is the elastic column: `Fill` soaks up the slack when
                // there's room and yields (truncates) first when there isn't, so
                // a tight viewport never collapses the session title.
                Constraint::Max(name_col_max),
                Constraint::Length(4),
                Constraint::Fill(1),
                Constraint::Length(ELAPSED_MAX_WIDTH),
            ]
        };
        if show_agent_logos {
            constraints.insert(3, Constraint::Length(super::agent_logos::COLUMNS));
        }
        let table = Table::new(rows, constraints)
            .header(header)
            // Top rule only — no side or bottom borders, so the list runs flush
            // to the edges (and down to the footer / preview) like the
            // header/footer ribbons. The title rides the top rule. Right padding
            // opens a one-cell gap between the last column and the detail panel;
            // padding insets only the content, so the top rule still spans the
            // full width and meets the detail panel's border.
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .padding(Padding::right(1))
                    .title(title),
            )
            .row_highlight_style(Style::default().bg(ui.highlight_bg))
            .highlight_symbol(Span::styled(
                ui.selection_symbol.clone(),
                Style::default().fg(ui.selection_fg),
            ))
            .highlight_spacing(HighlightSpacing::Always);

        frame.render_stateful_widget(table, area, &mut render_state);
        *self.table_state.offset_mut() = render_state.offset();
        self.table_rows = table_rows;
    }

    // =============================================================================
    // The preview panel
    // =============================================================================

    fn draw_preview(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.last_preview_rect = Some(area);

        // Lazily fill the parsed-lines cache. ANSI parsing over the ~2000 line
        // tail isn't trivial, and the preview text only changes on selection
        // moves or explicit refresh — every other redraw (status flips, fs
        // events) leaves it intact, so the cache absorbs them for free. Fade
        // each span in place (no per-line rebuild) and stamp the widest line
        // here, once per fill, so the per-frame draw never re-scans the cache.
        if self.preview_lines.is_none()
            && let Some(raw) = self.preview_text.as_deref()
        {
            let mut lines = ansi_to_lines(raw);
            for line in &mut lines {
                for span in &mut line.spans {
                    span.style = fade_style(span.style);
                }
            }
            self.preview_max_width = lines.iter().map(|l| l.width()).max().unwrap_or(0);
            self.preview_lines = Some(lines);
        }

        let placeholder: Vec<Line<'static>>;
        let (lines, max_line_width): (&[Line<'static>], usize) = match &self.preview_lines {
            Some(cached) => (cached.as_slice(), self.preview_max_width),
            None => {
                placeholder = vec![Line::from(Span::styled(
                    self.preview_placeholder(),
                    Style::default().add_modifier(Modifier::DIM),
                ))];
                let w = placeholder.iter().map(|l| l.width()).max().unwrap_or(0);
                (placeholder.as_slice(), w)
            }
        };

        // Top + bottom borders only — captain-miao usually shares the OS window
        // (and thus the cell width) with the previewed session, so left/right
        // borders would clip two cells off every line. A thick rule plus a row
        // of vertical padding visually separates the snapshot from real
        // terminal content above and below it.
        let border_style = Style::default().fg(Color::Blue);
        let block = Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_type(BorderType::Thick)
            .border_style(border_style)
            .padding(Padding::vertical(1));
        // The title rides the top border, so `inner` doesn't depend on it —
        // measure the content area first so the `↑` indicator can report the
        // scroll actually applied rather than the raw (possibly over-large)
        // field.
        let inner = block.inner(area);

        // Vertical scroll actually applied, clamped to the last screenful.
        let total_lines = lines.len();
        let visible_rows = inner.height as usize;
        let max_scroll = total_lines.saturating_sub(visible_rows);
        let scroll = self.preview_scroll.min(max_scroll);

        // Horizontal scroll clamped to the real clip point, then written back:
        // `scroll_preview_right` saturating-adds unbounded, so without this the
        // field inflates past the clip point — leftward scroll looks dead until
        // the excess drains, and the `preview_h_scroll == 0` auto-refresh gate
        // stays silently defeated even once the view is back at the left edge.
        let view_width = area.width as usize;
        let h_scroll = self.preview_h_scroll.min(
            max_line_width
                .saturating_sub(view_width)
                .min(u16::MAX as usize) as u16,
        );
        self.preview_h_scroll = h_scroll;

        // Surface vertical scroll, clipping, and horizontal scroll in the title.
        // When a line's content is wider than the view, the right edge gets
        // clipped — `<` / `>` pan horizontally so content past the edge is
        // still reachable.
        let mut title_parts: Vec<String> = Vec::new();
        if let Some(age) = self.preview_age_label() {
            title_parts.push(age);
        }
        if self.preview_text.is_some() && scroll > 0 {
            title_parts.push(format!("↑{scroll}"));
        }
        if h_scroll > 0 {
            title_parts.push(format!("→{h_scroll}"));
        }
        if max_line_width > view_width + h_scroll as usize {
            title_parts.push(format!("clipped {max_line_width}→{view_width}w"));
        }
        let title = if title_parts.is_empty() {
            " Terminal Preview ".to_string()
        } else {
            format!(" Terminal Preview  ({}) ", title_parts.join(", "))
        };

        let block = block.title(Span::styled(title, Style::default().bold()));
        frame.render_widget(block, area);

        // Show a window of `visible_rows` lines ending at `total - scroll`.
        // We clone only the visible slice — the rest of the cache stays put for
        // the next redraw.
        let end = total_lines.saturating_sub(scroll);
        let start = end.saturating_sub(visible_rows);
        let window: Vec<Line> = lines[start..end].to_vec();
        frame.render_widget(Paragraph::new(window).scroll((0, h_scroll)), inner);
    }

    // =============================================================================
    // Help, and the message log
    // =============================================================================

    fn draw_help(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let popup = centered_rect(70, 90, area);
        clear_overlay(frame, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Keybindings ", Style::default().bold()));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let section = |title: &'static str| {
            Line::from(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
        };
        let row = |keys: String, desc: &str| {
            Line::from(vec![
                Span::styled(format!("  {keys:<14}"), Style::default().fg(Color::Yellow)),
                Span::raw(desc.to_string()),
            ])
        };
        // Render the live binding(s) for a configurable command, so remaps in
        // `[keybinds]` show through. `(unbound)` when the user cleared it.
        let cmd = |c: Command| -> Line {
            let keys = self
                .keymap
                .keys_for(c)
                .unwrap_or_else(|| "(unbound)".to_string());
            row(keys, c.description())
        };

        let mut lines: Vec<Line> = vec![
            section("Navigation"),
            cmd(Command::SelectNext),
            cmd(Command::SelectPrev),
            row("g g".to_string(), "jump to top"),
            cmd(Command::JumpBottom),
            row("1..9".to_string(), "select Nth visible session"),
            row("C-1..C-9".to_string(), "select Nth and focus its window"),
        ];
        // Scrolling and refreshing a preview presuppose a preview to scroll. On
        // a backend that can't read a window at all (Ghostty) the panel only
        // ever holds the one-line explanation, so drop the keys rather than list
        // five that do nothing — the same treatment the unsupported `t` gets.
        if self.capabilities.capture {
            lines.extend([
                cmd(Command::ScrollPreviewUp),
                cmd(Command::ScrollPreviewDown),
                cmd(Command::ScrollPreviewLeft),
                cmd(Command::ScrollPreviewRight),
                cmd(Command::RefreshPreview),
            ]);
        }
        lines.extend([
            Line::from(""),
            section("Actions"),
            cmd(Command::FocusSelected),
            cmd(Command::NewSession),
            cmd(Command::NewSessionPrompt),
            cmd(Command::ResumePicker),
        ]);
        // `f` is the one action that turns on the *selected row's* backend
        // rather than on a global capability: a resume with no way to branch
        // has no fork to offer (`AgentCapabilities::fork`). Hide it there
        // instead of listing a key that does nothing, as the unsupported `t`
        // and the pool-only detach keys already do. With no row selected the
        // list is generic, so the key stays.
        if self
            .selected_session_ref()
            .is_none_or(|s| s.agent.capabilities().fork)
        {
            lines.push(cmd(Command::ForkSession));
        }
        lines.extend([
            cmd(Command::CopySessionId),
            cmd(Command::CloseSession),
            cmd(Command::RestartSelected),
            cmd(Command::RestartAll),
        ]);
        // Detach and steal only mean anything once something in front of us is
        // pooled — a host that pools its sessions, or a pooled row this machine's
        // daemon holds for a remote client. Otherwise a session *is* its window.
        // Hide them rather than list keys that only report they don't apply,
        // mirroring how the unsupported `t` is hidden on zellij.
        if self.pooling_in_play() {
            lines.push(cmd(Command::DetachRemote));
            lines.push(cmd(Command::StealAttach));
            lines.push(cmd(Command::AttachAll));
        }
        // zellij can't reparent a pane across tabs; drop the hint rather than
        // list a key that only errors.
        if self.capabilities.move_to_tab {
            lines.push(cmd(Command::MoveToTab));
        }
        lines.extend([
            cmd(Command::ShellTab),
            cmd(Command::JumpAttention),
            Line::from(""),
            section("Flags"),
            cmd(Command::TogglePin),
            cmd(Command::ToggleFollowUp),
            cmd(Command::ToggleTaskIdle),
            Line::from(""),
            section("Version control"),
            cmd(Command::VcsPush),
            cmd(Command::VcsPull),
            Line::from(""),
            section("Panels"),
            cmd(Command::TogglePreview),
            cmd(Command::ToggleDetail),
            cmd(Command::SessionDetail),
            cmd(Command::ToggleKeepAwake),
            Line::from(""),
            section("Workspace"),
            cmd(Command::EditDir),
        ]);
        let push_if_bound = |lines: &mut Vec<Line>, c: Command| {
            if self.keymap.keys_for(c).is_some() {
                lines.push(cmd(c));
            }
        };
        push_if_bound(&mut lines, Command::DefaultAgent);
        if self.capabilities.layout_is_a_choice() {
            push_if_bound(&mut lines, Command::SessionsLayout);
        }
        if self.backends.len() > 1 {
            push_if_bound(&mut lines, Command::DefaultHost);
        }
        // Remote hosts are gated behind the `remote` feature (work in progress);
        // hide the key rather than list one that only reports it's unavailable.
        if super::REMOTE_ENABLED {
            lines.push(cmd(Command::ManageHosts));
        }
        lines.extend([
            row("drag borders".to_string(), "resize splits"),
            Line::from(""),
            section("Modes"),
            cmd(Command::Search),
            cmd(Command::ClearSearch),
            cmd(Command::MessageLog),
            cmd(Command::DismissNotification),
            cmd(Command::Preferences),
            cmd(Command::Help),
            row(
                self.keymap
                    .keys_for(Command::Quit)
                    .map(|k| format!("{k} / C-c"))
                    .unwrap_or_else(|| "C-c".to_string()),
                "quit",
            ),
            Line::from(""),
            Line::from(Span::styled(
                "  Rebind via [keybinds] in config.toml",
                Style::default().add_modifier(Modifier::DIM),
            )),
        ]);

        let para = Paragraph::new(lines).wrap(Wrap { trim: false });
        self.help_rows = usize::from(inner.height);
        self.help_scroll = self
            .help_scroll
            .min(para.line_count(inner.width).saturating_sub(self.help_rows));
        frame.render_widget(
            para.scroll((self.help_scroll.min(u16::MAX as usize) as u16, 0)),
            inner,
        );
    }

    // =============================================================================
    // The footer
    // =============================================================================

    fn draw_footer(&self, frame: &mut ratatui::Frame, area: Rect) {
        // The footer is a zellij-style ribbon of "<key> <label>" hints, but the
        // colour alternation lands at the key/label seam rather than per hint:
        // every shortcut key shares one background (bright + bold, so it pops)
        // and every label the other (dim, so it recedes). A pending prefix
        // (Space / g) or the search `/` marker gets a distinct yellow badge pill.
        let spans = match &self.input_mode {
            _ if self.upgrade_notices.is_some() => {
                let mut spans = hint_pair("Enter", "next unread / done");
                spans.extend(hint_pair("Esc", "later"));
                spans.extend(hint_pair("j/k", "navigate"));
                spans.extend(hint_pair("Tab", "switch panel"));
                spans.extend(hint_pair("PgUp/PgDn", "scroll details"));
                spans
            }
            _ if self.confirmation.is_some() => self.confirmation.as_ref().unwrap().hints().spans,
            InputMode::Picker if self.launch_options.is_some() => {
                let mut spans = hint_pair("Enter", "keep & return");
                spans.extend(hint_pair(
                    "Ctrl-o",
                    self.launch_options.as_ref().unwrap().action_label(),
                ));
                spans.extend(hint_pair("Esc", "cancel"));
                spans.extend(hint_pair("[/]", "host page"));
                spans
            }
            InputMode::Normal if self.session_detail => {
                let mut spans = Vec::new();
                spans.extend(hint_pair("j/k", "scroll"));
                spans.extend(hint_pair("Esc", "close"));
                spans
            }
            InputMode::Normal if !self.pending_prefix.is_empty() => {
                // which-key: a prefix (e.g. Space, or Space v) is pending — show
                // what the next key can do, straight from the live keymap. The
                // chords typed so far lead as a badge pill.
                let prefix = self
                    .pending_prefix
                    .iter()
                    .map(|chord| chord.display())
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut spans = hint_badge(prefix);
                for (key, next) in self.keymap.continuations(&self.pending_prefix) {
                    let label = match next {
                        // Same gate as the `?` overlay: don't advertise a layout
                        // toggle on a backend where both layouts are the same thing.
                        super::keymap::Continuation::Run(Command::SessionsLayout)
                            if !self.capabilities.layout_is_a_choice() =>
                        {
                            continue;
                        }
                        super::keymap::Continuation::Run(command) => command.short_label(),
                        super::keymap::Continuation::Menu(label) => label,
                    };
                    spans.extend(hint_pair(&key, label));
                }
                spans
            }
            InputMode::Normal if self.pending_g => {
                // The bespoke `g` prefix has a single continuation (`g g`).
                let mut spans = hint_badge("g".to_string());
                spans.extend(hint_pair("g", "top"));
                spans
            }
            InputMode::Normal => {
                // Build the hint strip from the live keymap so remaps show
                // through; an unbound command's hint is dropped entirely.
                let hints = [
                    (Command::FocusSelected, "focus"),
                    (Command::NewSession, "new"),
                    (Command::ResumePicker, "resume"),
                    (Command::JumpAttention, "next attention"),
                    (Command::Search, "search"),
                    (Command::Help, "help"),
                    (Command::Quit, "quit"),
                ];
                let mut spans: Vec<Span<'static>> = Vec::new();
                for (c, label) in hints {
                    if let Some(key) = self.keymap.primary_key(c) {
                        spans.extend(hint_pair(&key, label));
                    }
                }
                // Advertise the leader itself (not one of its commands) so the
                // whole which-key menu is discoverable. Tracks a remapped leader.
                if let Some(prefix) = self.keymap.primary_prefix() {
                    spans.extend(hint_pair(&prefix, "more…"));
                }
                spans
            }
            InputMode::Help => {
                let mut spans = hint_pair("j/k", "scroll");
                spans.extend(hint_pair("g/G", "top/bottom"));
                spans.extend(hint_pair("Esc", "close"));
                spans
            }
            InputMode::Search => {
                // Render the buffer with a block cursor at the edit position,
                // reusing the picker's REVERSED-cursor approach so it tracks
                // readline motion (Ctrl-A/E, arrows) instead of always sitting
                // at the end. The buffer stays plain text between a leading `/`
                // badge pill and the trailing apply/cancel pills.
                let text = self.search_input.text();
                let cursor = self.search_input.cursor();
                let before = text[..cursor].to_string();
                let at: String = text[cursor..]
                    .chars()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_default();
                let after = if at.is_empty() {
                    String::new()
                } else {
                    text[cursor + at.len()..].to_string()
                };
                let reversed = Style::default().add_modifier(Modifier::REVERSED);
                let cursor_span = if at.is_empty() {
                    Span::styled(" ", reversed)
                } else {
                    Span::styled(at, reversed)
                };
                // The `/` badge pill's trailing pad already separates it from
                // the buffer, so the buffer follows directly.
                let mut spans = hint_badge("/".to_string());
                spans.push(Span::raw(before));
                spans.push(cursor_span);
                spans.push(Span::raw(after));
                spans.push(Span::raw("  "));
                spans.extend(hint_pair("Enter", "apply"));
                spans.extend(hint_pair("Esc", "cancel"));
                spans
            }
            InputMode::Picker => {
                let mut spans = hint_pair("type", "filter");
                spans.extend(hint_pair("↑/↓", "navigate"));
                spans.extend(hint_pair("Enter", "select"));
                // Esc means one thing on a free-input picker and two on a
                // filtering one (`Picker::handle_key`), so the label reads the
                // same flag the handler branches on rather than naming both.
                let free_input = self.picker.as_ref().is_some_and(|a| a.picker.free_input);
                spans.extend(hint_pair(
                    "Esc",
                    if free_input { "cancel" } else { "clear/cancel" },
                ));
                match self.picker.as_ref().map(|a| &a.kind) {
                    // Naming a worktree owns the keyboard, so the ribbon shows
                    // only what works there rather than a list of keys the
                    // intercept is swallowing.
                    Some(PickerKind::Workdir {
                        worktree: Some(arm),
                        ..
                    }) if arm.naming => {
                        spans = hint_pair("type", "worktree name (blank = auto)");
                        spans.extend(hint_pair("Enter", "done"));
                        spans.extend(hint_pair("Esc", "no worktree"));
                    }
                    Some(PickerKind::Workdir { agent, .. }) => {
                        // Put launch choices before editing hints so the
                        // selector remains discoverable in narrow terminals.
                        spans = hint_pair(
                            "Ctrl-o",
                            if self.launcher.focus.is_some() {
                                "search"
                            } else {
                                "settings"
                            },
                        );
                        spans.extend(hint_pair("Enter", "launch"));
                        if self.launcher.focus.is_some() {
                            spans.extend(hint_pair("hjkl", "navigate"));
                            spans.extend(hint_pair("1–4", "row"));
                            spans.extend(hint_pair("qwerasdf", "choose"));
                            spans.extend(hint_pair("[]", "page"));
                        } else {
                            spans.extend(hint_pair("Esc", "cancel"));
                            spans.extend(hint_pair("Ctrl-l", "parent"));
                            spans.extend(hint_pair("Tab", "complete"));
                            spans.extend(hint_pair("↑/↓", "navigate"));
                            spans.extend(hint_pair("Ctrl-d", "drop dir"));
                            spans.extend(hint_pair("Ctrl-t", "harness"));
                            spans.extend(hint_pair("Ctrl-h", "host"));
                            // Hidden for an agent that has no worktrees, the same
                            // rule as `t` on zellij and the layout toggle on tmux:
                            // don't offer a key that can only report it does nothing.
                            if agent.capabilities().worktrees {
                                spans.extend(hint_pair("Ctrl-g", "worktree"));
                            }
                        }
                    }
                    Some(PickerKind::Resume { .. }) => {
                        spans = hint_pair("Ctrl-o", "agent & host");
                        spans.extend(hint_pair("Enter", "resume"));
                        spans.extend(hint_pair("Esc", "clear/cancel"));
                        spans.extend(hint_pair("↑/↓", "navigate"));
                    }
                    _ => {}
                }
                spans
            }
            InputMode::DirEdit => {
                let mut spans = hint_pair("Tab/↑↓", "row");
                spans.extend(hint_pair("←→", "change"));
                spans.extend(hint_pair("^E", "emoji"));
                spans.extend(hint_pair("Enter", "save"));
                spans.extend(hint_pair("r", "reset"));
                spans.extend(hint_pair("Esc", "cancel"));
                spans
            }
            InputMode::Messages => {
                let mut spans = hint_pair("j/k", "scroll");
                spans.extend(hint_pair("g/G", "top/bottom"));
                spans.extend(hint_pair("Esc", "close"));
                spans
            }
            InputMode::Prefs if self.editing_models() => {
                let mut spans = hint_pair("Space", "toggle");
                spans.extend(hint_pair("↑/↓", "move"));
                spans.extend(hint_pair("r", "show all"));
                spans.extend(hint_pair("Esc", "back"));
                if self.picker.is_none() {
                    spans.extend(hint_pair("Ctrl-h", "host"));
                }
                spans
            }
            InputMode::Prefs => {
                let mut spans = hint_pair("j/k", "move");
                spans.extend(hint_pair("h/l", "pane"));
                spans.extend(hint_pair("Enter", "edit"));
                spans.extend(hint_pair("r", "reset"));
                spans.extend(hint_pair("Esc", "close"));
                spans
            }
            InputMode::HostEdit => self.host_hints(area.width),
        };
        // Fill the whole footer row with the flat bar background; the hint spans
        // render on top, keys as `KEY_BG` pills and labels inheriting the bar.
        frame.render_widget(Paragraph::new(Line::from(spans)).style(bar_style()), area);
    }
}

// =============================================================================
// Free helpers: wrapping, blink and spinner phases, tallies
// =============================================================================

/// Break `text` into byte ranges of at most `width` display cells each,
/// preferring a break just past a space and hard-breaking a token that wouldn't
/// fit on a line of its own.
///
/// Ranges rather than [`super::messages`]'s strings, and they tile the text
/// exactly rather than collapsing the whitespace between them: this wraps a
/// value under a cursor, so every byte offset has to keep pointing at the
/// character it did, and the double space a user typed has to still be one they
/// can delete. Pure.
pub(super) fn wrap_ranges(text: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let width = width.max(1);
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut used = 0usize;
    // This line's last break opportunity — the byte just past a space.
    let mut brk: Option<usize> = None;
    for (i, c) in text.char_indices() {
        let w = c.width().unwrap_or(0);
        // `i > start` so a single over-wide glyph still lands somewhere rather
        // than looping on a line it can never fit.
        if used + w > width && i > start {
            let cut = brk.filter(|b| *b > start).unwrap_or(i);
            out.push(start..cut);
            // What the break left behind rides on the new line with `c`.
            used = text[cut..i].width();
            start = cut;
            brk = None;
        }
        used += w;
        if c == ' ' {
            brk = Some(i + c.len_utf8());
        }
    }
    // Pushed even when empty: an empty field is still a row, and a text ending
    // exactly on a break has a (blank) line after it that the cursor can sit on.
    out.push(start..text.len());
    out
}

/// Squeeze arbitrary text — up to and including a host's multi-line refusal —
/// onto one row of `max` cells.
///
/// All three parts matter. **Flattening** is a correctness fix, not cosmetics: a
/// `\n` inside a `Span` doesn't wrap, it corrupts the row, and a `ConnState`
/// reason quotes host output verbatim. **Sanitizing** is the same argument
/// carried to its end: `split_whitespace` drops the whitespace controls but not
/// `ESC`, which a terminal executes rather than prints, so a host's stderr could
/// otherwise repaint the dashboard around its own error message (see
/// [`crate::backend::host_text_safe`]). **Truncating** with `truncate_str`'s `…`
/// then says the text was cut, where letting it run to the popup edge looks
/// like the whole message. Pure.
pub(super) fn one_line(text: &str, max: usize) -> String {
    let safe = crate::backend::host_text_safe(text);
    let flat = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_str(&flat, max)
}

/// The session table's trailing "still loading" line, or `None` when nothing is
/// dialing. Names the host while there's exactly one — the common case, and the
/// answer to "which box am I waiting on" without a trip to `Space h` — and falls
/// back to a count rather than a list, which would outgrow the Name column. The
/// `…` is the same "there's more coming" mark the truncations use. Pure.
pub(super) fn connecting_row_label(hosts: &[HostId]) -> Option<String> {
    match hosts {
        [] => None,
        [one] => Some(format!("loading sessions from {}…", one.0)),
        many => Some(format!(
            "loading sessions from {} remote hosts…",
            many.len()
        )),
    }
}

/// How long the connecting ☁️ stays lit, then dark, in one blink. Slow on
/// purpose and lit for most of the cycle: this says "hold on", not "look here",
/// so the cloud must still read as a steady header glyph out of the corner of an
/// eye — a fast or half-dark blink turns a routine handshake into an alarm.
/// Follows the status of a session that runs on a backend the dashboard no
/// longer launches into.
const NEEDS_RESTART_MARK: &str = " \u{21bb}"; // ↻

const CONNECT_BLINK_LIT: Duration = Duration::from_millis(900);
const CONNECT_BLINK_DARK: Duration = Duration::from_millis(500);

/// The blink phase at `since_epoch` — `true` while the cloud is lit. Pure, and a
/// function of the wall clock rather than a stored anchor so every draw agrees on
/// the phase without the App carrying animation state; a clock step just moves
/// the blink along, which nothing depends on.
pub(super) fn connect_blink_lit(since_epoch: Duration) -> bool {
    let period = (CONNECT_BLINK_LIT + CONNECT_BLINK_DARK).as_millis();
    since_epoch.as_millis() % period < CONNECT_BLINK_LIT.as_millis()
}

/// The frames a host row turns while its utilisation figures are on their way.
///
/// Braille rather than the ASCII `|/-\`: it occupies one cell whichever frame is
/// up, so the numbers that replace it don't shift the rest of the trailer along,
/// and the dots read as motion at a glance without the aggression of a spinning
/// slash. Every frame has the same dot count for the same reason — an even
/// weight is a spin, an uneven one is a flicker.
pub(super) const VITALS_SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// How long one frame holds. A tenth of a second reads as steady motion, and
/// matches the run loop's default idle tick so a spin costs one frame per
/// wake-up rather than forcing extra ones.
pub(super) const VITALS_SPINNER_STEP: Duration = Duration::from_millis(100);

/// The spinner's frame index at `since_epoch`. Pure, and off the wall clock
/// rather than a stored anchor for the same reason as [`connect_blink_lit`]:
/// every draw agrees on the phase without the App carrying animation state.
pub(super) fn vitals_spinner_frame(since_epoch: Duration) -> usize {
    let step = VITALS_SPINNER_STEP.as_millis().max(1);
    (since_epoch.as_millis() / step) as usize % VITALS_SPINNER.len()
}

/// The frame to draw right now.
pub(super) fn vitals_spinner_glyph() -> &'static str {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    VITALS_SPINNER[vitals_spinner_frame(since_epoch)]
}

/// The header's ☁️ host tally: one colored number per bucket, good → error →
/// down. It is an **aggregate**, never per-host detail — which host, and *why*
/// (including a `Failed` reason), lives one `Space h` away in the hosts panel,
/// so the header stays glanceable at any host count (§9).
///
/// An empty bucket is dropped rather than printed as a `0`: the all-healthy
/// case then reads as one green number, and a problem announces itself by a
/// second number *appearing* beside it. The numbers carry no labels at this
/// width, so color is what tells the buckets apart — which is also why a
/// failing host (a diagnosis waiting to be read) is loud where a merely
/// re-dialing one, expected to clear on its own, is dim.
///
/// The one exception is a host still *dialing*, which prints no number of its
/// own and instead forces the connected count on screen at zero: the alternative
/// is a header that reads "one host, and it's fine" through the whole handshake,
/// with the number then not moving when the link finally lands.
///
/// The cloud carries an explicit **variation selector** (`U+2601 U+FE0F`) and is
/// *not* dimmed. Bare `U+2601` is a text-presentation glyph: terminals render it
/// as a hairline outline in the foreground colour, which DIM then washes out to
/// invisible — reported as "I cannot see the cloud icon". The emoji
/// presentation is a filled, self-coloured 2-cell glyph that reads at a glance.
///
/// `lit` is the blink phase from [`connect_blink_lit`], and only a *dialing*
/// tally ever passes `false`: the cloud drops out for the dark half, replaced by
/// the two spaces `unicode-width` measures the VS16 sequence as, so the
/// right-aligned cluster beside it doesn't step sideways once a second. Blinking
/// the glyph rather than the numbers keeps the animation on the thing that means
/// "link", and off the counts a user is trying to read. Pure.
pub(super) fn host_tally_spans(
    tally: &HostTally,
    ui: &config::UiColors,
    lit: bool,
) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(if lit { "\u{2601}\u{FE0F}" } else { "  " })];
    let mut first = true;
    for (count, shown, style) in [
        // The connected count is printed even at zero while a host is still
        // dialing — "☁️0" is the honest reading of a link that hasn't come up,
        // and it's the number that ticks up as hosts land. Everywhere else an
        // empty bucket stays silent.
        (
            tally.good,
            tally.good > 0 || tally.connecting > 0,
            Style::default().fg(Color::Green),
        ),
        (
            tally.error,
            tally.error > 0,
            Style::default()
                .fg(ui.attention_fg)
                .add_modifier(Modifier::BOLD),
        ),
        (
            tally.down,
            tally.down > 0,
            Style::default().add_modifier(Modifier::DIM),
        ),
    ] {
        if shown {
            // No separator before the *first* number. `unicode-width` measures
            // the VS16 sequence as 2 cells and ratatui reserves them, but a
            // terminal that paints the glyph 1 cell wide then leaves the second
            // blank — so an explicit space on top read as a two-cell gulf
            // between the cloud and the count. Dropping it gives one visual
            // space in that case and a tight `☁️1` where the glyph really is two
            // cells; either way at most one space. Numbers still separate from
            // each other, where nothing else does the job.
            if !first {
                spans.push(Span::raw(" "));
            }
            first = false;
            spans.push(Span::styled(count.to_string(), style));
        }
    }
    spans
}

fn vcs_label(name: &str) -> Span<'static> {
    Span::styled(
        format!("{name:<9}"),
        Style::default().add_modifier(Modifier::DIM),
    )
}

fn vcs_field(name: &str, value: &str, value_style: Style) -> Line<'static> {
    Line::from(vec![
        vcs_label(name),
        Span::styled(value.to_string(), value_style),
    ])
}

/// Branch, upstream, how far the checkout has diverged, and the working tree.
/// Color is on the value.
///
/// `↑` is commits to push and `↓` is commits the remote has, as in lazygit. A
/// zero side is left off. Behind the remote needs attention. Ahead of it is
/// information. Both at once means a fast-forward pull cannot land, so that
/// is an error. Conflicts or an operation in progress are an error too, and
/// they share the tree row with dirty or clean. Detached needs attention. In
/// sync and clean stays dim.
fn vcs_ready_lines(
    snap: &cm_core::vcs::VcsSnapshot,
    ui: &crate::config::UiColors,
) -> Vec<Line<'static>> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let attention = Style::default().fg(ui.attention_fg);
    let error = Style::default().fg(ui.error_fg);
    let info = Style::default().fg(ui.header_fg);
    let branch = if snap.detached {
        match snap.head.as_deref() {
            Some(head) => format!("{head} (detached)"),
            None => "detached".to_string(),
        }
    } else {
        snap.head.clone().unwrap_or_else(|| "—".to_string())
    };
    let mut lines = vec![
        vcs_field(
            "Branch",
            &branch,
            if snap.detached {
                attention
            } else {
                Style::default()
            },
        ),
        vcs_field(
            "Upstream",
            snap.upstream.as_deref().unwrap_or("none"),
            if snap.upstream.is_none() {
                dim
            } else {
                Style::default()
            },
        ),
        vcs_sync_line(snap, dim, attention, error, info),
    ];
    if let Some(workspace) = &snap.workspace {
        lines.push(vcs_field("Worktree", workspace, Style::default()));
    }
    lines.push(vcs_field(
        "Tree",
        &vcs_tree_value(snap),
        vcs_tree_style(snap, ui),
    ));
    lines
}

/// `↑n` commits this checkout has that the upstream does not, `↓n` the other
/// way. In sync is a check mark. No upstream has nothing to count.
fn vcs_sync_line(
    snap: &cm_core::vcs::VcsSnapshot,
    dim: Style,
    attention: Style,
    error: Style,
    info: Style,
) -> Line<'static> {
    let mut spans = vec![vcs_label("Sync")];
    if snap.upstream_gone {
        spans.push(Span::styled("upstream gone", attention));
        return Line::from(spans);
    }
    if snap.upstream.is_none() {
        spans.push(Span::styled("—", dim));
        return Line::from(spans);
    }
    let freshness = snap.remote_check.label();
    if snap.ahead == 0 && snap.behind == 0 {
        spans.push(Span::styled(
            freshness.unwrap_or("✓"),
            if freshness.is_some() { attention } else { dim },
        ));
        return Line::from(spans);
    }
    let diverged = snap.ahead > 0 && snap.behind > 0;
    let ahead_style = if diverged { error } else { info };
    let behind_style = if diverged { error } else { attention };
    if snap.ahead > 0 {
        spans.push(Span::styled(format!("↑{}", snap.ahead), ahead_style));
    }
    if snap.behind > 0 {
        if snap.ahead > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(format!("↓{}", snap.behind), behind_style));
    }
    if let Some(label) = freshness {
        spans.push(Span::styled(format!(" · {label}"), attention));
    }
    Line::from(spans)
}

/// Clean, dirty, or conflicted, plus an in-progress operation when there is
/// one. Both describe the working tree, so they share a row.
fn vcs_tree_value(snap: &cm_core::vcs::VcsSnapshot) -> String {
    let condition = if snap.conflicts {
        Some("conflicts")
    } else if snap.dirty {
        Some("dirty")
    } else {
        None
    };
    match (condition, snap.operation.as_deref()) {
        (Some(condition), Some(operation)) => format!("{condition}, {operation}"),
        (Some(condition), None) => condition.to_string(),
        (None, Some(operation)) => operation.to_string(),
        (None, None) => "clean".to_string(),
    }
}

fn vcs_tree_style(snap: &cm_core::vcs::VcsSnapshot, ui: &crate::config::UiColors) -> Style {
    if snap.conflicts || snap.operation.is_some() {
        Style::default().fg(ui.error_fg)
    } else if snap.dirty {
        Style::default().fg(ui.attention_fg)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

fn vcs_outcome_style(snap: &cm_core::vcs::VcsSnapshot, ui: &crate::config::UiColors) -> Style {
    use cm_core::vcs::VcsOutcome;
    match snap.outcome {
        // Not a checkout is the ordinary case. Unsupported and a timeout are
        // worth a glance; the rest means the read failed.
        VcsOutcome::NotACheckout => Style::default().add_modifier(Modifier::DIM),
        VcsOutcome::Unsupported | VcsOutcome::TimedOut => Style::default().fg(ui.attention_fg),
        VcsOutcome::Ready => Style::default(),
        VcsOutcome::Missing | VcsOutcome::Denied | VcsOutcome::NoTool | VcsOutcome::Error => {
            Style::default().fg(ui.error_fg)
        }
    }
}

fn vcs_outcome_label(snap: &cm_core::vcs::VcsSnapshot) -> String {
    use cm_core::vcs::VcsOutcome;
    match snap.outcome {
        VcsOutcome::Unsupported => format!(
            "{} is not supported",
            snap.system.as_deref().unwrap_or("this system")
        ),
        VcsOutcome::NotACheckout => "not a version-control checkout".to_string(),
        VcsOutcome::Missing => "directory is gone".to_string(),
        VcsOutcome::Denied => "permission denied".to_string(),
        VcsOutcome::TimedOut => "timed out".to_string(),
        VcsOutcome::NoTool => "git is not on PATH".to_string(),
        VcsOutcome::Error => "git failed".to_string(),
        VcsOutcome::Ready => "ready".to_string(),
    }
}

#[cfg(test)]
mod vcs_sync_tests {
    use super::*;

    #[test]
    fn a_check_mark_requires_recent_remote_evidence() {
        use cm_core::vcs::{RemoteCheck, VcsSnapshot};
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for (check, expected) in [
            (RemoteCheck::NotChecked, "not checked"),
            (RemoteCheck::Failed, "check failed"),
            (RemoteCheck::Checked { at: now - 61 }, "stale"),
            (RemoteCheck::Checked { at: now }, "✓"),
        ] {
            let snapshot = VcsSnapshot {
                upstream: Some("origin/main".into()),
                remote_check: check,
                ..Default::default()
            };
            let line = vcs_sync_line(
                &snapshot,
                Style::default(),
                Style::default(),
                Style::default(),
                Style::default(),
            );
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert!(text.ends_with(expected), "{text}");
            assert_eq!(text.contains('✓'), expected == "✓");
        }
    }
}
