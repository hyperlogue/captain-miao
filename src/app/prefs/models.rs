//! Launcher model visibility is a per-harness presentation preference.
//! Both entry points use the unfiltered Tower inventory so every hidden
//! choice can be restored, even when the launcher has none left.
use super::{AgentKind, App, InputMode, centered_rect, clear_overlay};
use crate::app::PickerKind;
use crate::backend::tower_remote::{Inventory, LAUNCH_OPTIONS};
use crate::config;
use crate::state::HostId;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct ModelPrefs {
    agent: AgentKind,
    host: HostId,
    launcher: bool,
    cursor: usize,
    rows: Vec<(String, String)>,
    status: &'static str,
}

impl ModelPrefs {
    fn populate(&mut self, inventory: Option<&Inventory>) {
        self.status = "No selectable models on this host";
        if let Some(catalog) = inventory.and_then(|inv| inv.get(self.agent)) {
            self.rows = catalog
                .models
                .iter()
                .map(|m| (m.id.clone(), m.label.clone()))
                .collect();
        }
    }
}

impl App {
    pub(in crate::app) fn editing_models(&self) -> bool {
        self.prefs.as_ref().is_some_and(|st| st.models.is_some())
    }

    pub(in crate::app) fn open_launcher_models(&mut self) {
        let Some(PickerKind::Workdir { agent, host, .. }) = self.picker.as_ref().map(|p| &p.kind)
        else {
            return;
        };
        let (agent, host) = (*agent, host.clone());
        if self
            .launcher
            .inventory
            .as_ref()
            .and_then(|inv| inv.get(agent))
            .is_none_or(|cat| cat.models.is_empty())
        {
            return;
        }
        self.open_prefs();
        self.show_models(agent, host, true);
    }

    pub(super) fn show_models(&mut self, agent: AgentKind, host: HostId, launcher: bool) {
        let mut models = ModelPrefs {
            agent,
            host: host.clone(),
            launcher,
            cursor: 0,
            rows: vec![],
            status: "Tower with model support required",
        };
        if launcher {
            models.populate(self.launcher.inventory.as_deref());
        } else if let Some(link) = self
            .backend_for(&host)
            .and_then(|b| b.launch_tower())
            .filter(|l| l.supports(LAUNCH_OPTIONS))
            .cloned()
        {
            if let Some(inv) = link.cached_inventory() {
                models.populate(Some(&inv));
            } else {
                models.status = "Loading models…";
                self.start_background(
                    format!("prefs-models:{host}:{:p}", Arc::as_ptr(&link)),
                    async move {
                        let result = link.launch_inventory().await;
                        Ok((link, result))
                    },
                    move |app, (link, result)| {
                        if !app
                            .backend_for(&host)
                            .and_then(|b| b.launch_tower())
                            .is_some_and(|current| Arc::ptr_eq(&link, current))
                        {
                            return;
                        }
                        if let Some(view) = app.prefs.as_mut().and_then(|p| p.models.as_mut())
                            && !view.launcher
                            && view.host == host
                        {
                            match result {
                                Ok(inv) => view.populate(Some(&inv)),
                                Err(_) => view.status = "Catalog unavailable",
                            }
                        }
                    },
                );
            }
        }
        self.prefs.as_mut().expect("preferences open").models = Some(models);
    }

    pub(super) fn model_prefs_key(&mut self, key: KeyEvent) {
        let Some(st) = &mut self.prefs else { return };
        let Some(view) = &mut st.models else { return };
        let agent = view.agent;
        let id = agent.cli_subcommand();
        match key.code {
            KeyCode::Esc | KeyCode::Left => {
                let launcher = view.launcher;
                st.models = None;
                if launcher {
                    self.close_prefs();
                    self.input_mode = InputMode::Picker;
                    if let Some(inv) = self.launcher.inventory.clone() {
                        self.use_inventory(agent, inv);
                    }
                }
            }
            KeyCode::Char('h')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !view.launcher =>
            {
                let host = view.host.clone();
                let hosts = self.ordered_hosts();
                if let Some(i) = hosts.iter().position(|h| *h == host) {
                    self.show_models(agent, hosts[(i + 1) % hosts.len()].clone(), false);
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                view.cursor = (view.cursor + 1).min(view.rows.len().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => view.cursor = view.cursor.saturating_sub(1),
            KeyCode::Char('r') => {
                self.extra_prefs.hidden_models.remove(id);
                self.save_overrides();
            }
            KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('x')
                if key.kind == crossterm::event::KeyEventKind::Press =>
            {
                let Some((model, _)) = view.rows.get(view.cursor) else {
                    return;
                };
                let hidden = self.extra_prefs.hidden_models.entry(id.into()).or_default();
                if !hidden.remove(model) {
                    hidden.insert(model.clone());
                }
                if hidden.is_empty() {
                    self.extra_prefs.hidden_models.remove(id);
                }
                self.save_overrides();
            }
            _ => {}
        }
    }

    pub(super) fn draw_models(
        &self,
        view: &ModelPrefs,
        frame: &mut ratatui::Frame,
        area: ratatui::layout::Rect,
    ) {
        let popup = centered_rect(76, 68, area);
        clear_overlay(frame, popup);
        let cfg = config::get();
        let accent = Style::default().fg(cfg.colors.ui.title_fg).bold();
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                format!(
                    " Model visibility · {} · {} ",
                    view.agent.label(),
                    view.host.0
                ),
                accent,
            ))
            .title_bottom(" Applies on all hosts ");
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if view.rows.is_empty() {
            frame.render_widget(Paragraph::new(view.status), inner);
            return;
        }
        let rows = view.rows.iter().map(|(id, label)| {
            let hidden = self.extra_prefs.model_hidden(view.agent, id);
            ListItem::new(Line::from(vec![
                Span::styled(if hidden { "  [ ]  " } else { "  [✓]  " }, accent),
                Span::styled(
                    label.clone(),
                    if hidden {
                        Style::default().dim()
                    } else {
                        Style::default().bold()
                    },
                ),
                Span::styled(
                    if label == id {
                        String::new()
                    } else {
                        format!("   {id}")
                    },
                    Style::default().dim(),
                ),
            ]))
        });
        let mut state = ListState::default().with_selected(Some(view.cursor));
        frame.render_stateful_widget(
            List::new(rows)
                .highlight_symbol("›")
                .highlight_style(Style::default().bg(cfg.colors.picker.highlight_bg)),
            inner,
            &mut state,
        );
    }
}
