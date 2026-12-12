//! The two reusable input widgets: a text field and a filtered list.
//!
//! [`TextInput`] is a cursor-aware buffer with readline editing, used by
//! Search, every picker, and the host and directory forms. [`Picker`] is a
//! `TextInput` plus a filtered, scrollable [`PickerItem`] list — the shape
//! behind agent selection, workdir entry, the resume list, and the emoji grid.
//!
//! Both are **self-contained**: they own their state, take a key event, and
//! return a [`TextInputEvent`] / [`PickerEvent`] saying what happened. Neither
//! knows what it is picking, reaches the filesystem, or touches `App` — which
//! is what lets one implementation serve every `PickerKind`, and what keeps
//! the readline keybinds identical in all of them.
//!
//! What varies between pickers is supplied from outside: the items, the title,
//! and how a submission is interpreted (`keys.rs`). What is fixed lives here.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

use super::format::{centered_rect, clear_overlay, truncate_str};

// =============================================================================
// TextInput: cursor-aware buffer with readline-style keybinds
// =============================================================================

// =============================================================================
// TextInput: a cursor-aware buffer with readline keybinds
// =============================================================================

/// A single-line text input with a cursor and readline-style keybinds
/// (Ctrl-A/E/B/F/D/U/K/W, Alt-B/F/D, Home/End, arrow keys).
#[derive(Debug, Default, Clone)]
pub(crate) struct TextInput {
    buf: String,
    /// Byte offset into `buf`. Always at a char boundary.
    cursor: usize,
}

/// Outcome of feeding a key into `TextInput` — lets the caller notice
/// printable edits without a string diff, and catch Enter/Esc without
/// hardcoding char checks at every call site.
#[derive(Debug, PartialEq)]
pub(crate) enum TextInputEvent {
    /// Key didn't touch the buffer (e.g. an arrow pressed at the edge).
    Noop,
    /// Buffer changed.
    Changed,
    /// Cursor moved but buffer didn't.
    Moved,
    /// Key wasn't bound — passed through unhandled.
    Unhandled,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    /// A field pre-filled with `text`, cursor at the end — what a popup wants
    /// when it seeds a form from stored config.
    pub fn with_text(text: impl Into<String>) -> Self {
        let mut input = Self::new();
        input.set_text(text);
        input
    }

    pub fn text(&self) -> &str {
        &self.buf
    }
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.buf = text.into();
        self.cursor = self.buf.len();
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
    }

    fn prev_char_boundary(&self, idx: usize) -> usize {
        if idx == 0 {
            return 0;
        }
        let mut i = idx - 1;
        while i > 0 && !self.buf.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_char_boundary(&self, idx: usize) -> usize {
        if idx >= self.buf.len() {
            return self.buf.len();
        }
        let mut i = idx + 1;
        while i < self.buf.len() && !self.buf.is_char_boundary(i) {
            i += 1;
        }
        i
    }

    /// Byte offset at the start of the word before `idx`. A "word" is a run of
    /// non-whitespace, non-`/` characters — matches readline's default word
    /// boundary behavior well enough for path editing.
    fn prev_word_boundary(&self, idx: usize) -> usize {
        let bytes = self.buf.as_bytes();
        let mut i = idx;
        // Skip trailing separators.
        while i > 0 {
            let prev = self.prev_char_boundary(i);
            let c = bytes[prev] as char;
            if c.is_whitespace() || c == '/' {
                i = prev;
            } else {
                break;
            }
        }
        // Skip the word body.
        while i > 0 {
            let prev = self.prev_char_boundary(i);
            let c = bytes[prev] as char;
            if c.is_whitespace() || c == '/' {
                break;
            }
            i = prev;
        }
        i
    }

    fn next_word_boundary(&self, idx: usize) -> usize {
        let bytes = self.buf.as_bytes();
        let len = self.buf.len();
        let mut i = idx;
        while i < len {
            let c = bytes[i] as char;
            if c.is_whitespace() || c == '/' {
                i = self.next_char_boundary(i);
            } else {
                break;
            }
        }
        while i < len {
            let c = bytes[i] as char;
            if c.is_whitespace() || c == '/' {
                break;
            }
            i = self.next_char_boundary(i);
        }
        i
    }

    fn insert_char(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = self.prev_char_boundary(self.cursor);
        self.buf.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        true
    }

    fn delete_forward(&mut self) -> bool {
        if self.cursor >= self.buf.len() {
            return false;
        }
        let next = self.next_char_boundary(self.cursor);
        self.buf.replace_range(self.cursor..next, "");
        true
    }

    fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let start = self.prev_word_boundary(self.cursor);
        self.buf.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    fn delete_word_forward(&mut self) -> bool {
        if self.cursor >= self.buf.len() {
            return false;
        }
        let end = self.next_word_boundary(self.cursor);
        self.buf.replace_range(self.cursor..end, "");
        true
    }

    fn kill_to_start(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.buf.replace_range(0..self.cursor, "");
        self.cursor = 0;
        true
    }

    fn kill_to_end(&mut self) -> bool {
        if self.cursor >= self.buf.len() {
            return false;
        }
        self.buf.truncate(self.cursor);
        true
    }

    /// Feed a key. Returns what happened so callers can e.g. reset the item
    /// cursor on `Changed` but leave it alone on `Moved`.
    pub fn handle_key(&mut self, key: KeyEvent) -> TextInputEvent {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // Readline-ish control bindings. Ctrl-N/P are reserved by Picker for
        // item navigation and handled earlier.
        if ctrl {
            match key.code {
                KeyCode::Char('a') => {
                    if self.cursor == 0 {
                        return TextInputEvent::Noop;
                    }
                    self.cursor = 0;
                    return TextInputEvent::Moved;
                }
                KeyCode::Char('e') => {
                    if self.cursor == self.buf.len() {
                        return TextInputEvent::Noop;
                    }
                    self.cursor = self.buf.len();
                    return TextInputEvent::Moved;
                }
                KeyCode::Char('b') => {
                    if self.cursor == 0 {
                        return TextInputEvent::Noop;
                    }
                    self.cursor = self.prev_char_boundary(self.cursor);
                    return TextInputEvent::Moved;
                }
                KeyCode::Char('f') => {
                    if self.cursor >= self.buf.len() {
                        return TextInputEvent::Noop;
                    }
                    self.cursor = self.next_char_boundary(self.cursor);
                    return TextInputEvent::Moved;
                }
                KeyCode::Char('d') => {
                    return if self.delete_forward() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                KeyCode::Char('h') => {
                    return if self.backspace() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                KeyCode::Char('w') => {
                    return if self.delete_word_back() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                KeyCode::Char('u') => {
                    return if self.kill_to_start() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                KeyCode::Char('k') => {
                    return if self.kill_to_end() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                _ => {}
            }
        }

        if alt {
            match key.code {
                KeyCode::Char('b') => {
                    let new = self.prev_word_boundary(self.cursor);
                    if new == self.cursor {
                        return TextInputEvent::Noop;
                    }
                    self.cursor = new;
                    return TextInputEvent::Moved;
                }
                KeyCode::Char('f') => {
                    let new = self.next_word_boundary(self.cursor);
                    if new == self.cursor {
                        return TextInputEvent::Noop;
                    }
                    self.cursor = new;
                    return TextInputEvent::Moved;
                }
                KeyCode::Char('d') => {
                    return if self.delete_word_forward() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                KeyCode::Backspace => {
                    return if self.delete_word_back() {
                        TextInputEvent::Changed
                    } else {
                        TextInputEvent::Noop
                    };
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Left => {
                if self.cursor == 0 {
                    return TextInputEvent::Noop;
                }
                self.cursor = self.prev_char_boundary(self.cursor);
                TextInputEvent::Moved
            }
            KeyCode::Right => {
                if self.cursor >= self.buf.len() {
                    return TextInputEvent::Noop;
                }
                self.cursor = self.next_char_boundary(self.cursor);
                TextInputEvent::Moved
            }
            KeyCode::Home => {
                if self.cursor == 0 {
                    return TextInputEvent::Noop;
                }
                self.cursor = 0;
                TextInputEvent::Moved
            }
            KeyCode::End => {
                if self.cursor == self.buf.len() {
                    return TextInputEvent::Noop;
                }
                self.cursor = self.buf.len();
                TextInputEvent::Moved
            }
            KeyCode::Backspace => {
                if self.backspace() {
                    TextInputEvent::Changed
                } else {
                    TextInputEvent::Noop
                }
            }
            KeyCode::Delete => {
                if self.delete_forward() {
                    TextInputEvent::Changed
                } else {
                    TextInputEvent::Noop
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                TextInputEvent::Changed
            }
            _ => TextInputEvent::Unhandled,
        }
    }
}

// =============================================================================
// PickerItem / Picker
// =============================================================================

// =============================================================================
// Picker: a TextInput plus a filtered list
// =============================================================================

#[derive(Debug, Clone)]
/// One row of a [`Picker`]: what is shown, and what it means if chosen. The
/// picker never interprets these — `keys.rs` does, per `PickerKind`.
pub(in crate::app) struct PickerItem {
    pub primary: String,
    pub secondary: Option<Line<'static>>,
    pub primary_style: Style,
    /// Excluded by the caller's scope filter, independently of typed search.
    pub hidden: bool,
    pub filter_text: String,
    /// Opaque payload the caller can stash — for the workdir picker we put
    /// the raw (un-tilde-collapsed) path here so submission yields the exact
    /// string to launch.
    pub payload: Option<String>,
    /// Colored glyph rendered before the primary line. Reserved-width across
    /// items: rows without a prefix get blank padding so titles stay aligned.
    pub prefix: Option<(String, Color)>,
    /// Higher ranks first in the workdir picker (match quality + recency).
    /// Other pickers leave this at 0, so `filtered` order is insertion order.
    pub score: i32,
}

impl PickerItem {
    pub fn new(primary: impl Into<String>) -> Self {
        let p = primary.into();
        let filter_text = p.to_lowercase();
        Self {
            primary: p,
            secondary: None,
            primary_style: Style::default(),
            hidden: false,
            filter_text,
            payload: None,
            prefix: None,
            score: 0,
        }
    }

    /// Set the secondary (meta) line shown beneath the primary. Display-only —
    /// it does *not* fold into `filter_text`. Filter text is set exactly once
    /// (the `new` default of the lowercased primary, or an explicit
    /// `with_filter_text`), so builder call order can't silently pollute the
    /// filter.
    pub fn with_secondary(mut self, s: impl Into<Line<'static>>) -> Self {
        self.secondary = Some(s.into());
        self
    }

    pub fn with_primary_style(mut self, style: Style) -> Self {
        self.primary_style = style;
        self
    }

    pub fn with_filter_text(mut self, t: impl Into<String>) -> Self {
        self.filter_text = t.into().to_lowercase();
        self
    }

    pub fn with_payload(mut self, p: impl Into<String>) -> Self {
        self.payload = Some(p.into());
        self
    }

    pub fn with_prefix(mut self, icon: impl Into<String>, color: Color) -> Self {
        self.prefix = Some((icon.into(), color));
        self
    }

    pub fn with_score(mut self, score: i32) -> Self {
        self.score = score;
        self
    }
}

#[derive(Debug)]
/// What a keypress did to a [`Picker`], for the caller to act on. The picker
/// itself only ever moves its own cursor and filter.
pub(in crate::app) enum PickerEvent {
    Noop,
    /// The item cursor moved (Up/Down/Ctrl-N/Ctrl-P). Its own variant rather
    /// than a `Noop` because the workdir picker treats a deliberate move as the
    /// user naming a directory — it re-pins to it, and that pin then survives a
    /// host switch. Keeping the navigation keys listed in exactly one place is
    /// the point: a caller that had to recognise them itself would drift.
    Moved,
    Cancel,
    /// User picked the item at the given index (into `self.items`).
    Submit(usize),
    /// Free-input mode: user pressed Enter with no matching item selected, so
    /// the raw filter text is the accepted value. The consumer re-reads that
    /// text off the picker (`input.text()`), so the variant carries no payload.
    /// Only emitted when `free_input` is enabled.
    SubmitFree,
}

/// Telescope-style filterable picker popup: a search line on top, a list of
/// `PickerItem`s below. Owns input state and key handling; the caller
/// interprets submit events against its own item list.
#[derive(Debug)]
pub(in crate::app) struct Picker {
    pub title: String,
    pub placeholder: String,
    pub input: TextInput,
    pub cursor: usize,
    pub items: Vec<PickerItem>,
    pub size_percent: (u16, u16),
    /// True once the user has explicitly moved the cursor (Up/Down/Ctrl-N/P).
    /// Reset whenever the filter text changes.
    pub user_selected: bool,
    /// If true, Enter falls back to `SubmitFree` with the raw input only when
    /// the filtered list is empty. Used by the workdir picker, which injects
    /// the typed path as a ranked row so Enter is almost always `Submit`.
    pub free_input: bool,
    pub inactive_input: bool,
    /// Transient error shown under the search line (e.g. "not a directory").
    /// Cleared on the next edit. Set by the caller via `set_error`.
    pub error: Option<String>,
    /// A status line pinned to the **top of the popup**, above the search
    /// input, on a lifted background so it reads as chrome rather than as
    /// another list row.
    ///
    /// Resume filters stay visible here as the list changes.
    ///
    /// It sits at the *top* rather than the bottom because on a tall popup the
    /// two things that decide what Enter does — the settings and the path being
    /// typed — were a whole screen apart, with an empty list between them. The
    /// title, the settings and the input now read as one block.
    pub status_bar: Option<Line<'static>>,
    /// The items are still being fetched (a remote `ListResumable` round trip).
    /// Only changes the empty-list message — the picker is fully interactive
    /// meanwhile, so a slow host can't hold the UI.
    pub loading: bool,
    /// Blank rows between entries, useful for multi-line session summaries.
    pub item_spacing: u16,
}

pub(super) struct DirectoryHints {
    pub loading: bool,
    pub settings_active: bool,
}

impl Picker {
    pub fn new(title: impl Into<String>, items: Vec<PickerItem>) -> Self {
        Self {
            title: title.into(),
            placeholder: "Search…".to_string(),
            input: TextInput::new(),
            cursor: 0,
            items,
            size_percent: (70, 70),
            user_selected: false,
            free_input: false,
            inactive_input: false,
            error: None,
            status_bar: None,
            loading: false,
            item_spacing: 0,
        }
    }

    pub fn with_placeholder(mut self, p: impl Into<String>) -> Self {
        self.placeholder = p.into();
        self
    }

    pub fn with_size(mut self, w: u16, h: u16) -> Self {
        self.size_percent = (w, h);
        self
    }

    pub fn with_free_input(mut self, v: bool) -> Self {
        self.free_input = v;
        self
    }

    pub fn set_text(&mut self, t: impl Into<String>) {
        self.input.set_text(t);
        self.cursor = 0;
        self.user_selected = false;
        self.error = None;
    }

    /// Show a transient error under the search line. Cleared on the next edit.
    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.error = Some(msg.into());
    }

    /// Indices (into `self.items`) that pass the current filter, in order.
    pub fn filtered(&self) -> Vec<usize> {
        let q = self.input.text().to_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.hidden && item.filter_text.contains(&q))
            .map(|(i, _)| i)
            .collect()
    }

    /// Advance the item cursor by one, wrapping to the top. `total` is the
    /// filtered item count. Marks the selection as user-driven.
    fn move_cursor_down(&mut self, total: usize) {
        if total > 0 {
            self.cursor = (self.cursor + 1) % total;
            self.user_selected = true;
        }
    }

    /// Move the item cursor up by one, wrapping to the bottom.
    fn move_cursor_up(&mut self, total: usize) {
        if total > 0 {
            self.cursor = if self.cursor == 0 {
                total - 1
            } else {
                self.cursor - 1
            };
            self.user_selected = true;
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PickerEvent {
        let filtered = self.filtered();
        let total = filtered.len();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Item-list navigation. Ctrl-N/P/J/K are intercepted before the
        // TextInput gets them so they can't conflict with readline Ctrl-K.
        if ctrl {
            match key.code {
                KeyCode::Char('n') => {
                    self.move_cursor_down(total);
                    return PickerEvent::Moved;
                }
                KeyCode::Char('p') => {
                    self.move_cursor_up(total);
                    return PickerEvent::Moved;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                // Clear-then-cancel, except under `free_input`. On a filter the
                // text is a *view* of a list that is still there, so throwing it
                // away is cheap and the second Esc is right where the first one
                // left the hand. Under free input the text is the **value** —
                // the path being typed into the workdir picker — and there is
                // nothing to retype it from, so an Esc aimed at the popup that
                // silently ate the path instead is the worse of the two
                // mistakes. Cancel outright there.
                if self.free_input || self.input.is_empty() {
                    return PickerEvent::Cancel;
                }
                self.input.clear();
                self.cursor = 0;
                self.user_selected = false;
                self.error = None;
                return PickerEvent::Noop;
            }
            KeyCode::Down => {
                self.move_cursor_down(total);
                return PickerEvent::Moved;
            }
            KeyCode::Up => {
                self.move_cursor_up(total);
                return PickerEvent::Moved;
            }
            KeyCode::Enter => {
                // A highlighted item is reported via `Submit`. Clamp the cursor
                // to the filtered range exactly as `draw` does, so the
                // highlighted row and the submitted item can never disagree even
                // if a future item-mutation path forgets to fix up the cursor.
                // Free-input falls back to `SubmitFree` with the raw text only
                // when the filtered list is empty (the workdir picker injects
                // the typed path as a row, so this is the empty-input case).
                if !filtered.is_empty() {
                    return PickerEvent::Submit(filtered[self.cursor.min(filtered.len() - 1)]);
                }
                if self.free_input {
                    return PickerEvent::SubmitFree;
                }
                return PickerEvent::Noop;
            }
            _ => {}
        }

        match self.input.handle_key(key) {
            TextInputEvent::Changed => {
                self.cursor = 0;
                self.user_selected = false;
                self.error = None;
                PickerEvent::Noop
            }
            TextInputEvent::Moved | TextInputEvent::Noop | TextInputEvent::Unhandled => {
                PickerEvent::Noop
            }
        }
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        self.draw_popup(frame, area, None);
    }

    pub(super) fn draw_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        directory: Option<DirectoryHints>,
    ) {
        let (w, h) = self.size_percent;
        let popup = centered_rect(w, h, area);
        clear_overlay(frame, popup);

        let filtered = self.filtered();
        let total = self.items.iter().filter(|item| !item.hidden).count();
        let visible = filtered.len();
        let sel_display = if visible == 0 {
            0
        } else {
            self.cursor.min(visible - 1) + 1
        };

        // Position is within the filtered list, so the denominator is `visible`.
        // When a filter is hiding items, also surface the unfiltered total.
        let counter = if visible == total {
            format!("{sel_display} of {visible}")
        } else {
            format!("{sel_display} of {visible} ({total} total)")
        };
        let block = match self.title.is_empty() {
            true => Block::default().borders(Borders::ALL),
            false => Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ({counter}) ", self.title)),
        };
        let block = if let Some(hints) = &directory {
            let accent = Style::default().fg(crate::config::get().colors.ui.title_fg);
            let block =
                block.title_bottom(Line::from(" Ctrl-1…6 select   Tab complete ").right_aligned());
            let block = if self.inactive_input {
                block
            } else {
                block.border_style(accent)
            };
            if hints.loading {
                block.title(
                    Line::styled(
                        " Loading… ",
                        Style::default()
                            .fg(crate::config::get().colors.ui.attention_fg)
                            .bold(),
                    )
                    .right_aligned(),
                )
            } else {
                block
            }
        } else {
            block
        };
        let mut inner = block.inner(popup);
        frame.render_widget(block, popup);

        // Carve the status line off the top before the list is laid out, so it
        // never overlaps a row, then a rule under it separating the per-launch
        // settings from the input they govern. Both are skipped on a popup too
        // short to spare the row — the list is the point — and the rule goes
        // first, since it carries no information of its own.
        let (status_area, rule_area) = match &self.status_bar {
            Some(_) if inner.height >= 4 => {
                let status = Rect { height: 1, ..inner };
                inner.y += 1;
                inner.height -= 1;
                let rule = (inner.height >= 4).then(|| {
                    let area = Rect { height: 1, ..inner };
                    inner.y += 1;
                    inner.height -= 1;
                    area
                });
                (Some(status), rule)
            }
            _ => (None, None),
        };

        // Painted now rather than after the list, so the `visible == 0` early
        // return below can't drop it.
        // No background of its own: the line reads as part of the popup, not as
        // a selected row, so it inherits whatever the popup sits on.
        if let (Some(area), Some(line)) = (status_area, &self.status_bar) {
            frame.render_widget(Paragraph::new(line.clone()), area);
        }
        if let Some(area) = rule_area {
            // Drawn across the popup's *full* width, tees included, so it lands
            // on the side border cells and reads as part of the frame rather
            // than a dash floating inside it — which also means it must not be
            // dimmed, or the border would show a faded break at this row.
            let w = popup.width as usize;
            let rule = format!("\u{251c}{}\u{2524}", "\u{2500}".repeat(w.saturating_sub(2)));
            frame.render_widget(
                Paragraph::new(Span::raw(rule)),
                Rect {
                    x: popup.x,
                    width: popup.width,
                    ..area
                },
            );
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);

        let prompt_style = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
        let dim = Style::default().add_modifier(Modifier::DIM);
        let search_line = if self.input.is_empty() {
            Line::from(vec![
                Span::styled("/ ", prompt_style),
                Span::styled(self.placeholder.clone(), dim),
            ])
        } else {
            let text = self.input.text();
            let cursor = self.input.cursor();
            let before: String = text[..cursor].to_string();
            let at: String = text[cursor..]
                .chars()
                .next()
                .map(|c| c.to_string())
                .unwrap_or_default();
            let after: String = if at.is_empty() {
                String::new()
            } else {
                text[cursor + at.len()..].to_string()
            };
            // Render the cursor with `Modifier::REVERSED` so the terminal's own
            // theme picks the fg/bg combo — hardcoding colors breaks on themes
            // where e.g. `white` maps to a near-black shade.
            let reversed = if self.inactive_input {
                Style::default()
            } else {
                Style::default().add_modifier(Modifier::REVERSED)
            };
            let cursor_span = if at.is_empty() {
                Span::styled(" ", reversed)
            } else {
                Span::styled(at, reversed)
            };
            let mut spans = vec![
                Span::styled("/ ", prompt_style),
                Span::raw(before),
                cursor_span,
                Span::raw(after),
            ];
            if directory.is_none() && !self.items.is_empty() {
                spans.push(Span::styled(format!("   {visible}/{total}"), dim));
            }
            Line::from(spans)
        };
        // Keep the insertion point in view in the split launcher.
        let mut input = Paragraph::new(search_line);
        if self.free_input {
            use unicode_width::UnicodeWidthStr;
            let x = self.input.text()[..self.input.cursor()].width() + 3;
            let offset = x.saturating_sub(chunks[0].width as usize);
            input = input.scroll((0, offset.min(u16::MAX as usize) as u16));
        }
        frame.render_widget(input, chunks[0]);

        // Spacer line (chunks[1]) doubles as the error slot.
        if let Some(err) = &self.error {
            let err_style = Style::default().fg(crate::config::get().colors.ui.error_fg);
            frame.render_widget(
                Paragraph::new(Span::styled(format!("⚠ {err}"), err_style)),
                chunks[1],
            );
        }

        let list_area = chunks[2];
        if visible == 0 {
            if directory.is_some_and(|h| h.loading) {
                return;
            }
            let msg = if self.loading {
                "Loading…"
            } else if total == 0 && !self.items.iter().any(|item| item.hidden) {
                if self.free_input {
                    "Type a path and press Enter."
                } else {
                    "No items available."
                }
            } else {
                "No items match filter."
            };
            frame.render_widget(Paragraph::new(Span::styled(msg, dim)), list_area);
            return;
        }

        // Two-line rows when any item carries secondary meta, otherwise single-line rows.
        let has_secondary = self.items.iter().any(|i| i.secondary.is_some());
        let row_h: u16 = if has_secondary { 2 } else { 1 };
        let max_rows = ((list_area.height + self.item_spacing) as usize
            / (row_h + self.item_spacing) as usize)
            .max(1);
        let sel = self.cursor.min(visible - 1);
        let start = (sel + 1).saturating_sub(max_rows);
        let end = (start + max_rows).min(visible);

        let title_width = (list_area.width as usize).saturating_sub(4);
        // Reserve a constant prefix slot wide enough for the widest icon plus
        // a trailing space; rows without a prefix render blanks of the same
        // width so titles line up. Zero when no item carries a prefix.
        use unicode_width::UnicodeWidthStr;
        let max_prefix_width = self
            .items
            .iter()
            .filter_map(|i| i.prefix.as_ref().map(|(s, _)| s.as_str().width()))
            .max()
            .unwrap_or(0);
        let prefix_slot = if max_prefix_width > 0 {
            max_prefix_width + 1
        } else {
            0
        };
        // Subtle highlight for the selected row: a bg lift (which renders as
        // "slightly brighter than default" on dark themes and "slightly darker
        // than default" on light ones) plus a chevron on the left. No REVERSED
        // / BOLD so it stays calm.
        let cfg = crate::config::get();
        let picker = &cfg.colors.picker;
        let sel_row_style = Style::default().bg(picker.highlight_bg);
        let chevron_style = Style::default()
            .fg(picker.chevron_fg)
            .bg(picker.highlight_bg);
        let mut rows: Vec<Row> = Vec::with_capacity(end - start);
        for (i, &idx) in filtered[start..end].iter().enumerate() {
            let i = i + start;
            let item = &self.items[idx];
            let is_sel = i == sel;
            let width = title_width.saturating_sub(2 + prefix_slot);
            let title = item.primary.trim();
            let title_text = if self.free_input && title.width() > width {
                // Sibling directories share their prefix. Preserve the stem
                // even when the settings pane leaves little room for paths.
                use unicode_segmentation::UnicodeSegmentation;
                let mut remaining = width.saturating_sub(1);
                let mut start = title.len();
                for (idx, cluster) in title.grapheme_indices(true).rev() {
                    let Some(next) = remaining.checked_sub(cluster.width()) else {
                        break;
                    };
                    remaining = next;
                    start = idx;
                }
                format!("…{}", &title[start..])
            } else {
                truncate_str(title, width)
            };
            let mut spans: Vec<Span> = Vec::with_capacity(4);
            if is_sel {
                spans.push(Span::styled("\u{276F} ", chevron_style));
            } else {
                spans.push(Span::raw("  "));
            }
            if let Some(hints) = &directory {
                spans.push(super::launcher::shortcut(
                    (b'1' + (i - start) as u8) as char,
                    hints.settings_active,
                ));
                spans.push(Span::raw("  "));
            }
            if prefix_slot > 0 {
                if let Some((icon, color)) = &item.prefix {
                    let pad = " ".repeat(prefix_slot - icon.as_str().width());
                    spans.push(Span::styled(icon.clone(), Style::default().fg(*color)));
                    spans.push(Span::raw(pad));
                } else {
                    spans.push(Span::raw(" ".repeat(prefix_slot)));
                }
            }
            spans.push(Span::styled(title_text, item.primary_style));
            let title_line = Line::from(spans);

            let mut lines = vec![title_line];
            if let Some(meta) = &item.secondary {
                let mut meta = meta.clone().style(dim);
                meta.spans.insert(0, Span::raw(" ".repeat(2 + prefix_slot)));
                lines.push(meta);
            } else if has_secondary {
                lines.push(Line::from(""));
            }
            let row = Row::new(vec![Cell::from(lines)])
                .height(row_h)
                .bottom_margin(self.item_spacing);
            rows.push(if is_sel {
                row.style(sel_row_style)
            } else {
                row
            });
        }

        let table = Table::new(rows, [Constraint::Min(1)]);
        frame.render_widget(table, list_area);
    }
}
