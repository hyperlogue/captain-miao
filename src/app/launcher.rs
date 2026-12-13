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
use unicode_width::UnicodeWidthStr;

const KEYS: &str = "qwerasdf";
const COMPLETE: &str = "directory-suggestions";

fn shortcut(key: char, visible: bool) -> Span<'static> {
    Span::styled(
        if visible { key.to_string() } else { " ".into() },
        Style::default().fg(Color::Yellow).bold(),
    )
}

fn divider(frame: &mut Frame, area: Rect, title: Line<'_>) {
    if area.is_empty() {
        return;
    }
    let rule = format!("├{}┤", "─".repeat(area.width as usize));
    frame.render_widget(
        Line::from(rule),
        Rect::new(area.x - 1, area.y, area.width + 2, 1),
    );
    frame.render_widget(title, area);
}

fn footer(width: u16, hints: &[(&str, &str)]) -> Line<'static> {
    let mut line = Line::default();
    let compact = hints
        .iter()
        .map(|(k, v)| k.width() + v.width() + 3)
        .sum::<usize>()
        > width as usize + 1;
    for &(key, action) in hints {
        let gap = if compact || line.width() == 0 {
            " "
        } else {
            "  "
        };
        if line.width() + gap.len() + key.width() + 1 + action.width() > width as usize {
            continue;
        }
        line.push_span(gap);
        line.push_span(Span::styled(
            key.to_owned(),
            Style::default().fg(Color::Yellow).bold(),
        ));
        line.push_span(format!(" {action}"));
    }
    line
}

fn split_directory(path: &str) -> (&str, &str) {
    // A trailing slash identifies a completion. Keep it with the name.
    let split = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
    path.split_at(split)
}

fn path_tail(path: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if path.width() <= width {
        return path.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut remaining = width - 1;
    let mut start = path.len();
    for (i, g) in path.grapheme_indices(true).rev() {
        let Some(next) = remaining.checked_sub(g.width()) else {
            break;
        };
        remaining = next;
        start = i;
    }
    format!("…{}", &path[start..])
}

// When the visible tail would be ambiguous, show the first components
// after the shared prefix instead, e.g. …east/packages/… and …west/packages/….
fn parent_label(paths: &[(&str, &str)], parent: &str, name: &str, width: usize) -> String {
    let tail = path_tail(parent, width);
    let Some(suffix) = tail.strip_prefix('…') else {
        return tail;
    };
    let peers = paths
        .iter()
        .filter(|&&(p, n)| n == name && p != parent && p.ends_with(suffix));
    if peers.clone().next().is_none() {
        return tail;
    }
    let mut rest = parent;
    while let Some((_, next)) = rest.split_once('/') {
        let prefix = &parent[..parent.len() - next.len()];
        if !peers.clone().all(|(p, _)| p.starts_with(prefix)) {
            break;
        }
        rest = next;
    }
    format!("…{}", truncate_str(rest, width.saturating_sub(1)))
}

fn draw_directories(
    frame: &mut Frame,
    area: Rect,
    picker: &super::picker::Picker,
    loading: bool,
    accent: Style,
) -> usize {
    let filtered = picker.filtered();
    let count = filtered.len();
    let sel = picker.cursor.min(count.saturating_sub(1));
    let focused = !picker.inactive_input;
    let dim = Style::default().dim();
    let colors = &crate::config::get().colors;
    let spacer = area.height > 7 || picker.error.is_some();
    let [header, message, list] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(spacer)),
        Constraint::Min(0),
    ])
    .areas(area);
    let counter = if loading {
        "Loading…".to_owned()
    } else {
        format!("{}/{}", (sel + 1).min(count), count)
    };
    let [label, input, status] = Layout::horizontal([
        Constraint::Length(if area.width >= 36 { 12 } else { 0 }),
        Constraint::Min(1),
        Constraint::Length(counter.width() as u16 + 1),
    ])
    .areas(header);
    frame.render_widget(
        Line::styled(" Directory", if focused { accent } else { dim }),
        label,
    );
    picker.draw_input(frame, input, None);
    frame.render_widget(
        Line::styled(
            counter,
            if loading {
                Style::default().fg(colors.ui.attention_fg)
            } else {
                dim
            },
        ),
        status,
    );
    if let Some(err) = &picker.error {
        frame.render_widget(
            Line::styled(format!(" ⚠ {err}"), Style::default().fg(colors.ui.error_fg)),
            message,
        );
    }
    let rows = (list.height as usize).min(6);
    if count == 0 && !loading {
        let msg = if picker.input.is_empty() {
            " Type a path and press Enter."
        } else {
            " No items match filter."
        };
        frame.render_widget(Line::styled(msg, dim), list);
    }
    let start = (sel + 1).saturating_sub(rows);
    let paths: Vec<_> = filtered
        .iter()
        .skip(start)
        .take(rows)
        .map(|&idx| split_directory(&picker.items[idx].primary))
        .collect();
    let available = (list.width as usize).saturating_sub(9);
    let column = paths
        .iter()
        .map(|(_, n)| n.width())
        .max()
        .unwrap_or(0)
        .max(available / 4)
        .min(available / 2);
    for (i, &(parent, name)) in paths.iter().enumerate() {
        let selected = i + start == sel;
        let marker = match (selected, focused) {
            (true, true) => " › ",
            (true, false) => " • ",
            _ => "   ",
        };
        let title = path_tail(name, if parent.is_empty() { available } else { column });
        let padding = column.saturating_sub(title.width()) + 2;
        let parent_width = available - column;
        let suffix = parent_label(&paths, parent, name, parent_width);
        let mut line = Line::from(vec![
            Span::styled(marker, accent),
            shortcut((b'1' + i as u8) as char, true),
            Span::raw("  "),
            Span::styled(title, Style::default().bold()),
            Span::raw(" ".repeat(padding)),
            Span::styled(suffix, dim),
        ]);
        if selected && focused {
            line = line.style(Style::default().bg(colors.picker.highlight_bg));
        }
        frame.render_widget(line, Rect::new(list.x, list.y + i as u16, list.width, 1));
    }
    rows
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
    completions: Option<Completions>,
    pub searches: std::collections::HashMap<HostId, String>,
}

struct Completions {
    host: HostId,
    prefix: String,
    paths: Vec<String>,
    empty_directory: bool,
}

impl Completions {
    async fn lookup(
        host: HostId,
        prefix: String,
        remote: Option<&crate::backend::RemoteBackend>,
    ) -> anyhow::Result<Self> {
        // A trailing slash lists children. Only an empty listing needs
        // a separate check to distinguish an empty directory from a missing one.
        let (paths, empty_directory) = if let Some(remote) = remote {
            let paths = remote.complete_workdir(prefix.clone()).await?;
            let empty = prefix.ends_with('/')
                && paths.is_empty()
                && remote.check_workdir(prefix.clone()).await?;
            (paths, empty)
        } else {
            let lookup = prefix.clone();
            tokio::task::spawn_blocking(move || {
                let backend = cm_core::backend::LocalBackend::new();
                let paths = backend.complete_path(&lookup);
                let empty =
                    lookup.ends_with('/') && paths.is_empty() && backend.dir_exists(&lookup);
                (paths, empty)
            })
            .await?
        };
        Ok(Self {
            host,
            prefix,
            paths,
            empty_directory,
        })
    }

    fn covers(&self, host: &HostId, prefix: &str) -> bool {
        if self.host != *host || self.prefix == "~" {
            return false;
        }
        let Some(extra) = prefix.strip_prefix(&self.prefix) else {
            return false;
        };
        // A new component needs a child listing. A leading dot reveals
        // hidden entries omitted from the parent's ordinary listing.
        !extra.contains('/')
            && !(self.prefix.ends_with('/') && extra.starts_with('.'))
            && self.paths.iter().all(|path| path.starts_with(&self.prefix))
    }
}

impl Launcher {
    pub(super) fn suggestions(&self, prefix: &str) -> impl Iterator<Item = &str> {
        self.completions.iter().flat_map(move |result| {
            result
                .paths
                .iter()
                .map(String::as_str)
                .filter(move |path| result.prefix == prefix || path.starts_with(prefix))
        })
    }

    pub(super) fn confirmed_directory(&self, prefix: &str) -> bool {
        if prefix.ends_with('/') {
            return self.completions.as_ref().is_some_and(|result| {
                result.prefix == prefix && (result.empty_directory || !result.paths.is_empty())
            });
        }
        self.suggestions(prefix)
            .any(|path| path.trim_end_matches('/') == prefix)
    }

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
        self.launcher.completions = None;
    }
    pub(super) fn search_changed(&mut self) {
        self.workdir_generation = self.workdir_generation.wrapping_add(1);
        let Some(active) = &self.picker else { return };
        let PickerKind::Workdir { host, .. } = &active.kind else {
            return;
        };
        let host = host.clone();
        let query = active.picker.input.text().to_string();
        self.launcher.searches.insert(host.clone(), query.clone());
        let prefix = canonicalize_typed_workdir(&query);
        if self
            .launcher
            .completions
            .as_ref()
            .is_some_and(|result| result.covers(&host, &prefix))
        {
            self.sync_workdir_picker_list();
            return;
        }
        self.clear_completions();
        self.sync_workdir_picker_list();
        if prefix.is_empty() {
            return;
        }
        let remote = match self.backend_for(&host) {
            Some(b @ Backend::Remote(r))
                if b.conn_state().is_connected()
                    && tokio::runtime::Handle::try_current().is_ok() =>
            {
                Some(r.clone())
            }
            Some(Backend::Local(_)) if self.persistence.is_none() => {
                let paths = self.host_complete_path(&host, &prefix);
                self.launcher.completions = Some(Completions {
                    host,
                    prefix,
                    paths,
                    empty_directory: false,
                });
                self.sync_workdir_picker_list();
                return;
            }
            Some(Backend::Local(_)) => None,
            _ => return,
        };
        let target_host = host.clone();
        self.start_background(
            COMPLETE.into(),
            async move {
                // Debounce edits before starting an SSH request or a blocking directory read.
                tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                let result = Completions::lookup(target_host, prefix, remote.as_deref()).await;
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
                    Ok(result) => {
                        app.launcher.completions = Some(result);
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
                // The label uses 12 cells. The first option skips the
                // two-cell gap. Paged rows also reserve a badge.
                let pages = choices.len().div_ceil(count);
                let reserve = if pages > 1 {
                    10 + format!(" [{pages}/{pages}] ").len()
                } else {
                    11
                };
                let width = (self.launcher.width as usize).saturating_sub(reserve);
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
        let width = area.width.min(96);
        let height = area.height.min(19);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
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
        let colors = &crate::config::get().colors;
        let accent = Style::default().fg(colors.ui.title_fg).bold();
        let dim = Style::default().dim();
        let naming = worktree.as_ref().is_some_and(|w| w.naming);
        let border = Block::default().borders(Borders::ALL).title(Line::styled(
            format!(" {} ", active.picker.title),
            Style::default().bold(),
        ));
        clear_overlay(frame, popup);
        let inner = border.inner(popup);
        frame.render_widget(border, popup);
        // Drop the footer rule and spacers before reducing the six shortcuts.
        let [search, _, section, body, rule, help] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(u16::from(height >= 17)),
            Constraint::Length(1),
            Constraint::Length(5),
            Constraint::Length(u16::from(height >= 19)),
            Constraint::Length(1),
        ])
        .areas(inner);
        let rows = draw_directories(frame, search, &active.picker, loading, accent);
        self.launcher.directory_rows = Some(rows);
        divider(
            frame,
            section,
            Line::styled(
                "─ Settings ",
                if settings_active || naming {
                    accent
                } else {
                    Style::default().bold()
                },
            ),
        );
        divider(frame, rule, Line::default());
        let pick = if rows <= 1 {
            "Ctrl-1".to_owned()
        } else {
            format!("Ctrl-1…{rows}")
        };
        let mut hints = if naming {
            vec![("Enter", "done"), ("Esc", "cancel"), ("Blank", "auto-name")]
        } else if settings_active {
            vec![
                ("1–4", "row"),
                ("[]", "page"),
                ("Ctrl-o", "search"),
                ("Enter", "launch"),
                ("Esc", "back"),
            ]
        } else {
            vec![
                (pick.as_str(), "pick"),
                ("Tab", if help.width < 70 { "fill" } else { "complete" }),
                ("Ctrl-o", "settings"),
                ("Enter", "launch"),
                ("Esc", "close"),
            ]
        };
        if rows == 0 && !active.picker.inactive_input {
            hints.remove(0);
        }
        if settings_active
            && self
                .launcher
                .inventory
                .as_ref()
                .and_then(|inv| inv.get(*agent))
                .is_some_and(|cat| !cat.models.is_empty())
        {
            hints.push(("m", "visibility"));
        }
        if !active.picker.inactive_input {
            if !choices[2].is_empty() {
                hints.push(("Ctrl-y", "model"));
            }
            if !choices[3].is_empty() {
                hints.push(("Ctrl-r", "effort"));
            }
            hints.extend([("Ctrl-l", "parent"), ("Ctrl-d", "forget")]);
        }
        frame.render_widget(footer(help.width, &hints), help);
        if body.width != self.launcher.width {
            self.launcher.page = None;
        }
        self.launcher.width = body.width;
        let agents = self.enabled_harnesses();
        let selected = self.selected_settings(&choices, &agents);
        let mut lines = Vec::new();

        for (r, label) in ["Host", "Harness", "Model", "Effort"].iter().enumerate() {
            let focused = self.launcher.focus == Some(r);
            let mut line = Line::from(vec![
                Span::styled(if focused { "› " } else { "  " }, accent),
                shortcut((b'1' + r as u8) as char, settings_active),
                Span::styled(format!(" {label:<8}"), if focused { accent } else { dim }),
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
                line.push_span(Span::styled(
                    if r == 1 {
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
                    },
                    dim,
                ));
            } else {
                let badge = if pages > 1 {
                    format!(" [{}/{}] ", page + 1, pages)
                } else {
                    String::new()
                };
                for (j, value) in options.iter().enumerate().skip(page * size).take(size) {
                    if j % size != 0 {
                        line.push_span("  ");
                    }
                    line.push_span(shortcut(KEYS.as_bytes()[j % size] as char, focused));
                    line.push_span(" ");
                    let style = if Some(j) == selected_idx {
                        accent
                    } else {
                        Style::default()
                    };
                    if r == 1 && crate::config::get().ui.table.agent_logos {
                        let graphics = self.logo.caps.is_some_and(|size| size.w > 0 && size.h > 0);
                        line.push_span(super::agent_logos::launcher_icon(agents[j], graphics));
                        line.push_span(" ");
                    }
                    let available =
                        (body.width as usize).saturating_sub(line.width() + badge.len());
                    line.push_span(Span::styled(truncate_str(value, available), style));
                }
                if pages > 1 {
                    let pad = (body.width as usize).saturating_sub(line.width() + badge.len());
                    line.push_span(Span::styled(format!("{:pad$}{badge}", ""), accent));
                }
            }
            if focused {
                line = line.style(Style::default().bg(colors.picker.highlight_bg));
            }
            lines.push(line);
        }
        let name = match worktree {
            Some(w) if w.naming => format!("{}▏", w.name.text()),
            Some(w) if w.name.text().is_empty() => "auto-named".into(),
            Some(w) => w.name.text().into(),
            None if agent.capabilities().worktrees => "Off".into(),
            None => "Unavailable".into(),
        };
        let mut tree = Line::from(vec![
            Span::styled(
                if naming {
                    "›   Worktree  "
                } else {
                    "    Worktree  "
                },
                if naming { accent } else { dim },
            ),
            Span::styled(name, if worktree.is_some() { accent } else { dim }),
        ]);
        if naming {
            tree = tree.style(Style::default().bg(colors.picker.highlight_bg));
        } else if agent.capabilities().worktrees && !settings_active {
            tree.push_span(Span::styled("  Ctrl-g", dim));
        }
        lines.push(tree);
        if let Some(r) = self.launcher.focus
            && let Some(i) = selected[r]
            && let Some(value) = choices[r].get(i)
            && let Some(page) = self.launcher.page
            && i / self.per_page(r, &choices[r]) != page
            && section.width > 14
        {
            frame.render_widget(
                Line::styled(format!(" Selected: {value} "), accent),
                Rect::new(section.x + 13, section.y, section.width - 13, 1),
            );
        }
        frame.render_widget(Paragraph::new(lines), body);
    }
}
