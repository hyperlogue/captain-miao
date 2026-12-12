//! New-session settings share the directory picker's lifetime. Only the
//! focused row consumes option letters, so paths retain readline editing.
use super::{
    App, PickerKind, canonicalize_typed_workdir,
    format::{clear_overlay, truncate_str},
};
use crate::backend::tower_remote::{Catalog, Inventory, LAUNCH_OPTIONS, Overrides};
use crate::{agent::AgentKind, backend::Backend, state::HostId};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

use std::sync::Arc;

const KEYS: &str = "qwerasdf";
const COMPLETE: &str = "directory-suggestions";

pub(super) fn shortcut(key: char, visible: bool) -> Span<'static> {
    Span::styled(
        if visible { key.to_string() } else { " ".into() },
        Style::default().fg(Color::Yellow).bold(),
    )
}

#[derive(Default)]
pub(super) struct Launcher {
    pub focus: Option<usize>,
    pub options: Overrides,
    pub catalog: Catalog,
    pub(super) inventory: Option<Arc<Inventory>>,
    // Consume the opening row once, after filtering hidden models. A later
    // dashboard refresh or a visit to model preferences must not reapply it.
    initial: Option<Overrides>,
    pub(super) loading: bool,
    pub(super) pending_directory: Option<String>,
    reason: &'static str,
    // Only bracket navigation overrides the selected option’s page.
    page: Option<usize>,
    width: u16,
    directory_rows: Option<usize>,
    pub matches: Vec<String>,
    pub searches: std::collections::HashMap<HostId, String>,
}

impl Launcher {
    pub(super) fn available(&self, agent: AgentKind) -> bool {
        self.inventory
            .as_ref()
            .is_none_or(|list| list.get(agent).is_some())
    }

    fn preselect(&mut self, agent: AgentKind, initial: Overrides) {
        if let Some(id) = initial.model {
            let models = &self.catalog.models;
            // Claude may report a context-window suffix on the same version.
            let matched = models.iter().find(|m| m.id == id).or_else(|| {
                let base = id.strip_suffix("[1m]")?;
                models
                    .iter()
                    .find(|m| agent == AgentKind::Claude && m.id == base)
            });
            let Some(model) = matched else { return };
            self.options.model = Some(model.id.clone());
        }
        self.options.effort = initial.effort.filter(|e| self.efforts().contains(e));
    }

    pub(super) fn waiting_for_initial(&self) -> bool {
        self.loading && self.initial.is_some()
    }

    fn model(&self) -> Option<usize> {
        let id = self.options.model.as_ref()?;
        self.catalog.models.iter().position(|m| &m.id == id)
    }
    fn efforts(&self) -> &[String] {
        self.model().map_or(&self.catalog.default_efforts, |i| {
            &self.catalog.models[i].efforts
        })
    }
}

impl App {
    pub(super) fn refresh_catalog(&mut self, initial: Option<Overrides>) {
        self.launcher.initial = initial.filter(|o| o.model.is_some() || o.effort.is_some());
        self.launcher.pending_directory = None;
        self.workdir_generation = self.workdir_generation.wrapping_add(1);
        let Some(active) = &mut self.picker else {
            return;
        };
        let PickerKind::Workdir { agent, host, .. } = &active.kind else {
            return;
        };
        let (agent, host) = (*agent, host.clone());
        if std::mem::take(&mut self.launcher.options) != Overrides::default() {
            active
                .picker
                .set_error("Model and effort reset for the new target");
        }
        self.launcher.inventory = None;
        self.launcher.loading = false;
        self.launcher.catalog = Catalog::default();
        self.launcher.reason = "";
        let Some(link) = self
            .backend_for(&host)
            .and_then(Backend::launch_tower)
            .cloned()
        else {
            return;
        };
        if !link.supports(LAUNCH_OPTIONS) {
            return;
        }
        if let Some(inventory) = link.cached_inventory() {
            self.use_inventory(agent, inventory);
            return;
        }
        let key = format!("launch-catalog:{host}:{:p}", Arc::as_ptr(&link));
        self.launcher.reason = "Loading…";
        // Keep the read alive across harness changes and picker closes. The
        // same host can use the reply even if a different row is now focused.
        self.start_background(
            key.clone(),
            async move {
                let result = link.launch_inventory().await;
                Ok((link, result))
            },
            move |app, (link, result)| {
                let Some(PickerKind::Workdir {
                    host: target,
                    agent,
                    ..
                }) = app.picker.as_ref().map(|a| &a.kind)
                else {
                    return;
                };
                if *target != host || !app.launcher.loading {
                    return;
                }
                let owner = app.backend_for(&host).and_then(Backend::launch_tower);
                if !owner.is_some_and(|l| Arc::ptr_eq(l, &link)) {
                    return;
                }
                app.finish_catalog(*agent, result.ok());
            },
        );
        self.launcher.loading = self.operations.contains(&key);
        if !self.launcher.loading {
            self.launcher.reason = "Catalog unavailable";
        }
    }

    pub(super) fn finish_catalog(&mut self, agent: AgentKind, inventory: Option<Arc<Inventory>>) {
        self.launcher.loading = false;
        if let Some(inventory) = inventory {
            self.use_inventory(agent, inventory);
        } else {
            self.launcher.reason = "Catalog unavailable";
        }
        if self.launcher.focus == Some(2) && self.launcher.catalog.models.is_empty() {
            self.focus_setting((!self.launcher.efforts().is_empty()).then_some(3));
        }
        if let Some(directory) = self.launcher.pending_directory.take()
            && directory == self.selected_workdir()
            && let Some(action) = self.submit_workdir()
        {
            self.pending_actions.push_back(action);
        }
    }

    pub(super) fn use_inventory(&mut self, agent: AgentKind, inventory: Arc<Inventory>) {
        let initial = self.launcher.initial.take();
        self.launcher.reason = if let Some(catalog) = inventory.get(agent) {
            self.launcher.catalog = catalog.clone();
            self.launcher
                .catalog
                .models
                .retain(|model| !self.extra_prefs.model_hidden(agent, &model.id));
            if let Some(initial) = initial {
                self.launcher.preselect(agent, initial);
            } else if self.launcher.options.model.is_some() && self.launcher.model().is_none() {
                self.launcher.options = Overrides::default();
                if let Some(active) = &mut self.picker {
                    active
                        .picker
                        .set_error("Selected model hidden. Model and effort reset to default.");
                }
            }
            if !catalog.models.is_empty() && self.launcher.catalog.models.is_empty() {
                "All models hidden · m to manage"
            } else {
                ""
            }
        } else {
            "Harness unavailable"
        };
        self.launcher.inventory = Some(inventory);
        if matches!(self.launcher.focus, Some(1 | 2)) {
            self.launcher.page = None;
        }
    }

    pub(super) fn close_launcher(&mut self) {
        self.operations.cancel_read(COMPLETE);
        self.launcher = Launcher::default();
    }

    pub(super) fn clear_completions(&mut self) {
        self.operations.cancel_read(COMPLETE);
        self.launcher.matches.clear();
    }
    pub(super) fn search_changed(&mut self) {
        self.workdir_generation = self.workdir_generation.wrapping_add(1);
        self.clear_completions();
        self.sync_workdir_picker_list();
        let Some(active) = &self.picker else { return };
        let PickerKind::Workdir { host, .. } = &active.kind else {
            return;
        };
        let host = host.clone();
        let query = active.picker.input.text().to_string();
        self.launcher.searches.insert(host.clone(), query.clone());
        if query.is_empty() {
            return;
        }
        let prefix = canonicalize_typed_workdir(&query);
        let remote = match self.backend_for(&host) {
            Some(b @ Backend::Remote(r))
                if b.conn_state().is_connected()
                    && tokio::runtime::Handle::try_current().is_ok() =>
            {
                Some(r.clone())
            }
            Some(Backend::Local(_)) if self.persistence.is_none() => {
                self.launcher.matches = self.host_complete_path(&host, &prefix);
                self.sync_workdir_picker_list();
                return;
            }
            Some(Backend::Local(_)) => None,
            _ => return,
        };
        self.start_background(
            COMPLETE.into(),
            async move {
                // Debounce edits before starting an SSH request or a blocking directory read.
                tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                let result = if let Some(r) = &remote {
                    r.complete_workdir(prefix).await
                } else {
                    tokio::task::spawn_blocking(move || {
                        cm_core::backend::LocalBackend::new().complete_path(&prefix)
                    })
                    .await
                    .map_err(anyhow::Error::from)
                };
                Ok((remote, result))
            },
            move |app, (owner, result)| {
                let Some(active) = &app.picker else { return };
                let PickerKind::Workdir { host: target, .. } = &active.kind else {
                    return;
                };
                if *target != host || active.picker.input.text() != query {
                    return;
                }
                if let Some(owner) = owner {
                    let Some(Backend::Remote(current)) = app.backend_for(&host) else {
                        return;
                    };
                    if !std::sync::Arc::ptr_eq(current, &owner) {
                        return;
                    }
                }
                match result {
                    Ok(matches) => {
                        app.launcher.matches = matches;
                        app.sync_workdir_picker_list();
                    }
                    Err(e) => {
                        if let Some(a) = &mut app.picker {
                            a.picker.set_error(format!("Completion failed: {e}"));
                        }
                    }
                }
            },
        );
    }

    pub(super) fn pick_directory(&mut self, slot: usize) {
        let Some(active) = &mut self.picker else {
            return;
        };
        let p = &mut active.picker;
        let rows = self.launcher.directory_rows.unwrap_or(6);
        let index = (p.cursor + 1).saturating_sub(rows) + slot;
        if slot >= rows || index >= p.filtered().len() {
            return;
        }
        p.cursor = index;
        p.user_selected = true;
        self.repin_workdir_from_cursor();
        self.focus_setting(Some(0));
    }

    pub(super) fn fill_directory(&mut self, parent: bool) {
        let Some(active) = &mut self.picker else {
            return;
        };
        let p = &mut active.picker;
        let Some(path) = p
            .filtered()
            .get(p.cursor)
            .and_then(|i| p.items[*i].payload.as_deref())
        else {
            return;
        };
        let path = path.trim_end_matches('/');
        let text = if !parent {
            format!("{path}/")
        } else {
            match path {
                "" => "/",
                "~" => "~",
                _ => match path.rsplit_once('/') {
                    Some(("", _)) => "/",
                    Some((p, _)) => p,
                    None => ".",
                },
            }
            .to_string()
        };
        if p.input.text() == text {
            return;
        }
        p.set_text(text);
        self.search_changed();
    }
    pub(super) fn select_harness(&mut self, next: AgentKind) {
        let Some(active) = &mut self.picker else {
            return;
        };
        let PickerKind::Workdir {
            agent, worktree, ..
        } = &mut active.kind
        else {
            return;
        };
        if *agent == next {
            return;
        }
        *agent = next;
        if !agent.capabilities().worktrees && worktree.take().is_some() {
            active.picker.set_error("Worktree cleared for this harness");
        }
        self.refresh_catalog(None);
    }

    pub(super) fn enabled_harnesses(&self) -> Vec<AgentKind> {
        self.agent_order
            .iter()
            .filter_map(|(a, on)| (*on && self.launcher.available(*a)).then_some(*a))
            .collect()
    }

    fn choices(&self) -> [Vec<String>; 4] {
        [
            self.ordered_hosts().into_iter().map(|h| h.0).collect(),
            self.enabled_harnesses()
                .iter()
                .map(|a| a.label().to_string())
                .collect(),
            if self.launcher.catalog.models.is_empty() {
                vec![]
            } else {
                std::iter::once("Default".into())
                    .chain(self.launcher.catalog.models.iter().map(|m| m.label.clone()))
                    .collect()
            },
            if self.launcher.efforts().is_empty() {
                vec![]
            } else {
                std::iter::once("Default".into())
                    .chain(self.launcher.efforts().iter().cloned())
                    .collect()
            },
        ]
    }

    fn per_page(&self, row: usize, choices: &[String]) -> usize {
        use unicode_width::UnicodeWidthStr;
        if self.launcher.width == 0 {
            return KEYS.len();
        }
        let overhead = if row == 1 && crate::config::get().ui.table.agent_logos {
            7
        } else {
            4
        };
        // Keep the same key count across pages, but don't charge every
        // choice for the width of the longest label.
        (2..=KEYS.len().min(choices.len()))
            .rev()
            .find(|&count| {
                let reserve = if count < choices.len() { 22 } else { 13 };
                let width = self.launcher.width.saturating_sub(reserve) as usize;
                choices
                    .chunks(count)
                    .all(|page| page.iter().map(|s| s.width() + overhead).sum::<usize>() <= width)
            })
            .unwrap_or(1)
    }

    fn focus_setting(&mut self, row: Option<usize>) {
        self.launcher.focus = row;
        self.launcher.page = None;
        if let Some(a) = &mut self.picker {
            a.picker.inactive_input = row.is_some();
        }
    }

    pub(super) fn toggle_launcher_focus(&mut self) {
        self.focus_setting(self.launcher.focus.is_none().then_some(0));
    }

    fn selected_settings(
        &self,
        choices: &[Vec<String>; 4],
        agents: &[AgentKind],
    ) -> [Option<usize>; 4] {
        let Some(PickerKind::Workdir { agent, host, .. }) = self.picker.as_ref().map(|a| &a.kind)
        else {
            return [None; 4];
        };
        [
            choices[0].iter().position(|h| h == &host.0),
            agents.iter().position(|a| a == agent),
            Some(self.launcher.model().map_or(0, |i| i + 1)),
            Some(
                self.launcher
                    .options
                    .effort
                    .as_ref()
                    .and_then(|v| self.launcher.efforts().iter().position(|e| e == v))
                    .map_or(0, |i| i + 1),
            ),
        ]
    }

    pub(super) fn settings_key(&mut self, key: KeyEvent) {
        let Some(row) = self.launcher.focus else {
            return;
        };
        let code = match (key.modifiers, key.code) {
            (KeyModifiers::CONTROL, KeyCode::Char('b'))
            | (KeyModifiers::NONE, KeyCode::Char('h')) => KeyCode::Left,
            (KeyModifiers::CONTROL, KeyCode::Char('f'))
            | (KeyModifiers::NONE, KeyCode::Char('l')) => KeyCode::Right,
            (KeyModifiers::CONTROL, KeyCode::Char('p'))
            | (KeyModifiers::NONE, KeyCode::Char('k')) => KeyCode::Up,
            (KeyModifiers::CONTROL, KeyCode::Char('n'))
            | (KeyModifiers::NONE, KeyCode::Char('j')) => KeyCode::Down,
            (KeyModifiers::NONE, code) => code,
            _ => return,
        };
        match code {
            KeyCode::Esc => return self.focus_setting(None),
            KeyCode::Up => return self.focus_setting(Some((row + 3) % 4)),
            KeyCode::Down => return self.focus_setting(Some((row + 1) % 4)),
            KeyCode::Char(c @ '1'..='4') => {
                return self.focus_setting(Some((c as u8 - b'1') as usize));
            }
            KeyCode::Char('m') => return self.open_launcher_models(),
            _ => {}
        }
        self.choose_setting(row, code);
    }

    pub(super) fn cycle_launch_setting(&mut self, row: usize) {
        self.choose_setting(row, KeyCode::Right);
    }

    fn choose_setting(&mut self, row: usize, code: KeyCode) {
        let choices = self.choices();
        let len = choices[row].len();
        if len == 0 {
            return;
        }
        let agents = self.enabled_harnesses();
        let current = self.selected_settings(&choices, &agents)[row];
        let size = self.per_page(row, &choices[row]);
        let page = self.launcher.page.unwrap_or(current.unwrap_or(0) / size);
        let i = match code {
            KeyCode::Left => (current.unwrap_or(0) + len - 1) % len,
            KeyCode::Right => current.map_or(0, |i| (i + 1) % len),
            KeyCode::Char('[') => {
                self.launcher.page = Some(page.saturating_sub(1));
                return;
            }
            KeyCode::Char(']') => {
                self.launcher.page = Some((page + 1).min(len.div_ceil(size) - 1));
                return;
            }
            KeyCode::Char(c) => {
                let Some(index) = KEYS.find(c) else { return };
                if index >= size || page * size + index >= len {
                    return;
                }
                page * size + index
            }
            _ => return,
        };
        let Some(active) = &mut self.picker else {
            return;
        };
        let PickerKind::Workdir { host, .. } = &mut active.kind else {
            return;
        };
        match row {
            1 => {
                let Some(next) = agents.get(i) else { return };
                self.select_harness(*next);
            }
            0 => {
                let Some(next) = choices[0].get(i) else {
                    return;
                };
                if host.0 != *next {
                    *host = HostId(next.clone());
                    self.reseed_workdir_for_host();
                }
            }
            2 => {
                self.launcher.options.model = i
                    .checked_sub(1)
                    .map(|j| self.launcher.catalog.models[j].id.clone());
                if self
                    .launcher
                    .options
                    .effort
                    .as_ref()
                    .is_some_and(|e| !self.launcher.efforts().contains(e))
                {
                    self.launcher.options.effort = None;
                    active.picker.set_error("Effort reset for this model");
                }
            }
            3 => {
                self.launcher.options.effort =
                    i.checked_sub(1).map(|j| self.launcher.efforts()[j].clone());
            }
            _ => return,
        }
        self.workdir_generation = self.workdir_generation.wrapping_add(1);
        if self.launcher.focus == Some(row) || (row == 2 && self.launcher.focus == Some(3)) {
            self.launcher.page = None;
        }
        if matches!(code, KeyCode::Char(_)) {
            let choices = self.choices();
            self.focus_setting(
                (row + 1..4)
                    .find(|r| !choices[*r].is_empty() || (*r == 2 && self.launcher.loading)),
            );
        }
    }

    pub(super) fn draw_launcher(&mut self, frame: &mut Frame, area: Rect) {
        let width = (area.width - area.width / 6).min(96);
        let height = area
            .height
            .saturating_sub(u16::from(area.height > 19))
            .min(21);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let [search, settings] = Layout::vertical([
            Constraint::Length(height.saturating_sub(7).min(10)),
            Constraint::Min(0),
        ])
        .areas(popup);
        self.launcher.directory_rows = Some(search.height.saturating_sub(4) as usize);
        let choices = self.choices();
        let Some(active) = &self.picker else { return };
        let PickerKind::Workdir {
            agent,
            host,
            worktree,
            ..
        } = &active.kind
        else {
            return;
        };
        let loading = self.operations.contains(COMPLETE)
            || self.operations.contains(&self.recent_dirs_operation(host));
        let settings_active = self.launcher.focus.is_some();
        active.picker.draw_popup(
            frame,
            search,
            Some(super::picker::DirectoryHints {
                loading,
                settings_active,
            }),
        );
        clear_overlay(frame, settings);
        let accent = Style::default()
            .fg(crate::config::get().colors.ui.title_fg)
            .bold();
        let dim = Style::default().dim();
        let colors = &crate::config::get().colors;
        let border = Block::default().borders(Borders::ALL);
        let border = if settings_active {
            border.border_style(accent)
        } else {
            border.title(
                Line::styled(" Ctrl-o focus ", Style::default().fg(Color::DarkGray))
                    .right_aligned(),
            )
        };
        let border = if settings_active
            && self
                .launcher
                .inventory
                .as_ref()
                .and_then(|inv| inv.get(*agent))
                .is_some_and(|cat| !cat.models.is_empty())
        {
            border.title_bottom(Line::from(" m model visibility ").right_aligned())
        } else {
            border
        };
        let border = if !settings_active && !active.picker.inactive_input {
            let mut hints = Vec::new();
            if !choices[2].is_empty() {
                hints.push("Ctrl-y model");
            }
            if !choices[3].is_empty() {
                hints.push("Ctrl-r effort");
            }
            if hints.is_empty() {
                border
            } else {
                border.title_bottom(
                    Line::styled(
                        format!(" {} ", hints.join("   ")),
                        Style::default().fg(Color::DarkGray),
                    )
                    .right_aligned(),
                )
            }
        } else {
            border
        };
        let body = border.inner(settings);
        frame.render_widget(border, settings);
        if body.width != self.launcher.width {
            self.launcher.page = None;
        }
        self.launcher.width = body.width;
        let agents = self.enabled_harnesses();
        let selected = self.selected_settings(&choices, &agents);
        let mut lines = Vec::new();
        let gap = body.height.saturating_sub(5) as usize;
        for (r, label) in ["Host", "Harness", "Model", "Effort"].iter().enumerate() {
            let focused = self.launcher.focus == Some(r);
            let mut line = Line::from(vec![
                Span::styled(if focused { "›" } else { " " }, accent),
                shortcut((b'1' + r as u8) as char, settings_active),
                Span::styled(
                    format!(" {label:<8} "),
                    if focused { accent.reversed() } else { accent },
                ),
            ]);
            let options = &choices[r];

            let size = self.per_page(r, options);
            let pages = options.len().div_ceil(size);
            let selected_idx = selected[r];
            let page = if focused {
                self.launcher
                    .page
                    .unwrap_or(selected_idx.unwrap_or(0) / size)
                    .min(pages.saturating_sub(1))
            } else {
                selected_idx.unwrap_or(0) / size
            };
            if options.is_empty() {
                line.push_span("  ");
                line.push_span(Span::raw(if r == 1 {
                    "No enabled harnesses on host".into()
                } else if r == 3
                    && self.launcher.options.model.is_none()
                    && self
                        .launcher
                        .catalog
                        .models
                        .iter()
                        .any(|m| !m.efforts.is_empty())
                {
                    "Default · choose a model first".into()
                } else if self.launcher.reason.is_empty() {
                    "Default".into()
                } else {
                    format!("Default · {}", self.launcher.reason)
                }));
            } else {
                for (j, value) in options.iter().enumerate().skip(page * size).take(size) {
                    line.push_span("  ");
                    line.push_span(shortcut(KEYS.as_bytes()[j % size] as char, focused));
                    line.push_span(" ");
                    let style = if Some(j) == selected_idx {
                        Style::default().bold().reversed()
                    } else {
                        Style::default()
                    };
                    if r == 1 && crate::config::get().ui.table.agent_logos {
                        let graphics = self.logo.caps.is_some_and(|size| size.w > 0 && size.h > 0);
                        line.push_span(super::agent_logos::launcher_icon(agents[j], graphics));
                        line.push_span(" ");
                    }
                    let available = (body.width as usize)
                        .saturating_sub(line.width() + if pages > 1 { 10 } else { 0 });
                    line.push_span(Span::styled(truncate_str(value, available), style));
                }
                if pages > 1 {
                    let badge = format!("[{}/{}] ", page + 1, pages);
                    let pad = (body.width as usize).saturating_sub(line.width() + badge.len());
                    line.push_span(Span::styled(format!("{:pad$}{badge}", ""), accent));
                }
            }
            if focused {
                line = line.style(Style::default().bg(colors.picker.highlight_bg));
            }
            lines.push(line);
            if r < gap {
                lines.push(Line::default());
            }
        }
        let name = match worktree {
            Some(w) if w.naming => format!("{}▏ Enter done  Esc cancel", w.name.text()),
            Some(w) if w.name.text().is_empty() => "auto-named".into(),
            Some(w) => w.name.text().into(),
            None if agent.capabilities().worktrees => "Off".into(),
            None => "Unavailable".into(),
        };
        lines.push(Line::from(vec![
            Span::styled("   Worktree   ", accent),
            Span::raw(name),
            Span::styled(
                if agent.capabilities().worktrees {
                    "  Ctrl-g"
                } else {
                    ""
                },
                dim,
            ),
        ]));
        if let Some(r) = self.launcher.focus
            && let Some(i) = selected[r]
            && let Some(value) = choices[r].get(i)
            && let Some(page) = self.launcher.page
            && i / self.per_page(r, &choices[r]) != page
            && settings.height > 1
        {
            frame.render_widget(
                Line::styled(format!(" Selected: {value} "), accent),
                Rect::new(settings.x + 1, settings.bottom() - 1, body.width, 1),
            );
        }
        frame.render_widget(Paragraph::new(lines), body);
    }
}
