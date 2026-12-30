//! The create and edit agent form: one row per field of the protocol's `FIELDS` table,
//! repeatable rows for lists (rooms, hosts, mounts, env), inline validation as you type,
//! and the command that saving will run.

use super::source::{Action, Snapshot};
use super::spec::{self, AgentSpec, Draft, Field, FieldError, Rules};
use super::theme::Theme;
use super::widgets::{centered, fit, hints, modal};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use std::collections::HashSet;

/// One focusable line of the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Field(Field),
    Item(Field, usize),
    Add(Field),
    Save,
    Cancel,
}

impl Row {
    fn field(self) -> Option<Field> {
        match self {
            Row::Field(f) | Row::Item(f, _) | Row::Add(f) => Some(f),
            _ => None,
        }
    }
}

pub enum Outcome {
    Stay,
    Cancel,
    /// Valid and changed: the action to send and its CLI command.
    Save(Box<Action>, String),
    /// Valid but nothing changed.
    Unchanged,
}

pub struct Form {
    pub draft: Draft,
    /// The agent before editing; None when creating.
    pub original: Option<AgentSpec>,
    /// Creating for an existing Cortadis agent that runs elsewhere: move it here.
    pub move_here: bool,
    pub focus: usize,
    scroll: usize,
    touched: HashSet<Field>,
    tried: bool,
    harness_ids: Vec<String>,
    harnesses: Vec<(String, bool)>,
    taken: Vec<String>,
    max_cpus: u32,
    /// Where each row was drawn, for mouse clicks: (row index, area).
    pub hits: Vec<(usize, Rect)>,
    /// Where each section's name was drawn in the side nav.
    nav_hits: Vec<(usize, Rect)>,
}

/// The form's sections, in order, as the side nav lists them.
pub const SECTIONS: [&str; 5] = ["Basics", "Rooms", "Sandbox", "Limits", "Trust"];

pub fn section_of(f: Field) -> usize {
    let path = f.path();
    match path {
        "name" | "harness" | "dir" | "permissions" | "sync" => 0,
        "rooms" | "listen" => 1,
        "restart" | "idle_timeout_secs" | "transcript_keep_days" | "transcript_max_mb" => 3,
        _ if path.starts_with("limits.") => 3,
        _ if path.starts_with("trust.") || path.starts_with("decisions.") => 4,
        // The sandbox settings, and any field newer than this build.
        _ => 2,
    }
}

impl Form {
    fn with(snap: &Snapshot, draft: Draft, original: Option<AgentSpec>) -> Self {
        Self {
            draft,
            original,
            move_here: false,
            focus: 0,
            scroll: 0,
            touched: HashSet::new(),
            tried: false,
            harness_ids: snap.harnesses.iter().map(|h| h.id.clone()).collect(),
            harnesses: snap
                .harnesses
                .iter()
                .map(|h| (h.id.clone(), h.version.is_some()))
                .collect(),
            taken: snap.agents.iter().map(|a| a.spec.name.clone()).collect(),
            max_cpus: snap.machine.cores,
            hits: Vec::new(),
            nav_hits: Vec::new(),
        }
    }

    pub fn create(snap: &Snapshot) -> Self {
        let harness = snap
            .harnesses
            .iter()
            .find(|h| h.enabled && h.ready)
            .or_else(|| snap.harnesses.iter().find(|h| h.enabled))
            .map(|h| h.id.clone())
            .unwrap_or_default();
        let mut draft = Draft::from_spec(&AgentSpec::new("", harness, "/"));
        if let Some(dir) = Field::by_path("dir") {
            draft.set(dir, "");
        }
        Self::with(snap, draft, None)
    }

    /// "Run here" for one of your Cortadis agents on another machine (or on none): a new
    /// agent form with its name fixed, that moves it here when saved.
    pub fn run_here(snap: &Snapshot, name: &str) -> Self {
        let mut form = Self::create(snap);
        if let Some(f) = Field::by_path("name") {
            form.draft.set(f, name);
        }
        form.move_here = true;
        form.focus = 1;
        form
    }

    pub fn edit(snap: &Snapshot, spec: &AgentSpec) -> Self {
        let mut form = Self::with(snap, Draft::from_spec(spec), Some(spec.clone()));
        form.focus = 1; // The name is fixed; start on the harness.
        form
    }

    pub fn title(&self) -> String {
        match &self.original {
            None if self.move_here => format!(
                "Run {} here",
                Field::by_path("name")
                    .map(|f| self.draft.get(f))
                    .unwrap_or_default()
            ),
            None => "New agent".into(),
            Some(s) => format!("Edit {}", s.name),
        }
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for f in Field::all() {
            if f.is_list() {
                rows.extend((0..self.draft.list(f).len()).map(|i| Row::Item(f, i)));
                rows.push(Row::Add(f));
            } else {
                rows.push(Row::Field(f));
            }
        }
        rows.push(Row::Save);
        rows.push(Row::Cancel);
        rows
    }

    fn rules(&self) -> Rules<'_> {
        Rules {
            taken_names: if self.original.is_none() {
                Some(&self.taken)
            } else {
                None
            },
            harnesses: &self.harnesses,
            max_cpus: self.max_cpus,
        }
    }

    pub fn validate(&self) -> Result<AgentSpec, Vec<FieldError>> {
        spec::validate(&self.draft, &self.rules())
    }

    /// The error to show on a row: only once its field was touched or a save was tried,
    /// so a fresh form isn't all red.
    fn error_for(&self, row: Row, errors: &[FieldError]) -> Option<String> {
        let (field, item) = match row {
            Row::Field(f) => (f, None),
            Row::Item(f, i) => (f, Some(i)),
            _ => return None,
        };
        if !self.tried && !self.touched.contains(&field) {
            return None;
        }
        errors
            .iter()
            .find(|e| e.field == field && e.item == item)
            .map(|e| e.message.clone())
    }

    /// What saving would run right now.
    pub fn preview(&self) -> Result<Option<String>, usize> {
        match self.validate() {
            Err(e) => Err(e.len()),
            Ok(spec) => Ok(match &self.original {
                None if self.move_here => Some(format!("{} --move", spec::create_command(&spec))),
                None => Some(spec::create_command(&spec)),
                Some(old) => spec::update_command(old, &spec),
            }),
        }
    }

    pub fn save(&mut self) -> Outcome {
        self.tried = true;
        match self.validate() {
            Err(_) => Outcome::Stay,
            Ok(spec) => match &self.original {
                None if self.move_here => {
                    let cmd = format!("{} --move", spec::create_command(&spec));
                    Outcome::Save(Box::new(Action::CreateHere(spec)), cmd)
                }
                None => {
                    let cmd = spec::create_command(&spec);
                    Outcome::Save(Box::new(Action::Create(spec)), cmd)
                }
                Some(old) => match spec::update_command(old, &spec) {
                    None => Outcome::Unchanged,
                    Some(cmd) => Outcome::Save(Box::new(Action::Update(spec)), cmd),
                },
            },
        }
    }

    fn editable(&self, row: Row) -> bool {
        match row {
            Row::Field(f) if f.path() == "name" => self.original.is_none() && !self.move_here,
            Row::Field(f) => !f.is_choice(),
            Row::Item(..) => true,
            _ => false,
        }
    }

    fn move_focus(&mut self, down: bool) {
        let n = self.rows().len();
        self.focus = if down {
            (self.focus + 1) % n
        } else {
            (self.focus + n - 1) % n
        };
        // Skip the fixed name when editing.
        if self.original.is_some() && self.focus == 0 {
            self.focus = if down { 1 } else { n - 1 };
        }
    }

    fn touch(&mut self, row: Row) {
        if let Some(f) = row.field() {
            self.touched.insert(f);
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        let rows = self.rows();
        let row = rows[self.focus.min(rows.len() - 1)];
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Outcome::Cancel,
            KeyCode::Char('s') if ctrl => return self.save(),
            KeyCode::Up | KeyCode::BackTab => {
                self.touch(row);
                self.move_focus(false);
            }
            KeyCode::Down | KeyCode::Tab => {
                self.touch(row);
                self.move_focus(true);
            }
            KeyCode::Enter => match row {
                Row::Save => return self.save(),
                Row::Cancel => return Outcome::Cancel,
                Row::Add(f) => {
                    let list = self.draft.list_mut(f);
                    list.push(String::new());
                    // The new item sits where the Add row was.
                }
                _ => {
                    self.touch(row);
                    self.move_focus(true);
                }
            },
            KeyCode::Left | KeyCode::Right if matches!(row, Row::Field(f) if f.is_choice()) => {
                if let Row::Field(f) = row {
                    self.draft
                        .step(f, key.code == KeyCode::Right, &self.harness_ids);
                    self.touch(row);
                }
            }
            KeyCode::Char(' ') if matches!(row, Row::Field(f) if f.is_choice()) => {
                if let Row::Field(f) = row {
                    self.draft.step(f, true, &self.harness_ids);
                    self.touch(row);
                }
            }
            KeyCode::PageDown => self.jump_section(row, true),
            KeyCode::PageUp => self.jump_section(row, false),
            KeyCode::Char('d') if ctrl => self.remove_item(row),
            KeyCode::Delete => self.remove_item(row),
            KeyCode::Backspace if self.editable(row) => {
                if let Row::Item(f, i) = row
                    && self.draft.list(f)[i].is_empty()
                {
                    self.remove_item(row);
                    return Outcome::Stay;
                }
                if let Some(text) = self.text_mut(row) {
                    text.pop();
                }
                self.touch(row);
            }
            KeyCode::Char(c) if !ctrl && self.editable(row) => {
                if let Some(text) = self.text_mut(row) {
                    text.push(c);
                }
                self.touch(row);
            }
            _ => {}
        }
        Outcome::Stay
    }

    /// Focus the first row of the next (or previous) section.
    fn jump_section(&mut self, row: Row, down: bool) {
        let current = row.field().map_or(SECTIONS.len(), section_of);
        let target = if down {
            current + 1
        } else {
            current.saturating_sub(1)
        };
        self.focus_section(target.min(SECTIONS.len() - 1));
    }

    fn focus_section(&mut self, section: usize) {
        let rows = self.rows();
        if let Some(i) = rows
            .iter()
            .position(|r| r.field().is_some_and(|f| section_of(f) == section))
        {
            // The fixed name can't take focus; start Basics on the harness instead.
            self.focus = if i == 0 && self.original.is_some() {
                1
            } else {
                i
            };
        }
    }

    fn text_mut(&mut self, row: Row) -> Option<&mut String> {
        match row {
            Row::Field(f) => self.draft.text_mut(f),
            Row::Item(f, i) => self.draft.list_mut(f).get_mut(i),
            _ => None,
        }
    }

    fn remove_item(&mut self, row: Row) {
        if let Row::Item(f, i) = row {
            self.draft.list_mut(f).remove(i);
            self.touched.insert(f);
        }
    }

    /// A click: focus the row under it, and press the buttons.
    pub fn on_click(&mut self, x: u16, y: u16) -> Outcome {
        if let Some((section, _)) = self
            .nav_hits
            .iter()
            .find(|(_, r)| r.contains((x, y).into()))
        {
            self.focus_section(*section);
            return Outcome::Stay;
        }
        let hit = self
            .hits
            .iter()
            .find(|(_, r)| r.contains((x, y).into()))
            .map(|(i, _)| *i);
        let Some(i) = hit else { return Outcome::Stay };
        let rows = self.rows();
        let before = rows[self.focus.min(rows.len() - 1)];
        self.touch(before);
        self.focus = i;
        match rows[i] {
            Row::Save => self.save(),
            Row::Cancel => Outcome::Cancel,
            Row::Add(f) => {
                self.draft.list_mut(f).push(String::new());
                Outcome::Stay
            }
            Row::Field(f) if f.is_choice() => {
                self.draft.step(f, true, &self.harness_ids);
                self.touched.insert(f);
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, t: &Theme, area: Rect) {
        let rows = self.rows();
        let errors = self.validate().err().unwrap_or_default();
        let field_rows = rows.len() - 2;

        // Display lines: a heading before each section, a blank line between them.
        enum Item {
            Heading(usize),
            Blank,
            Row(usize),
        }
        let mut items = Vec::new();
        let mut last_section = None;
        for (i, row) in rows.iter().enumerate().take(field_rows) {
            let section = row.field().map_or(0, section_of);
            if last_section != Some(section) {
                if last_section.is_some() {
                    items.push(Item::Blank);
                }
                items.push(Item::Heading(section));
                last_section = Some(section);
            }
            items.push(Item::Row(i));
        }

        let box_area = centered(area, 108, items.len() as u16 + 8);
        frame.render_widget(Clear, box_area);
        let block = modal(t, &self.title()).title_bottom(hints(
            t,
            &[
                ("↑↓", "field"),
                ("pgup/pgdn", "section"),
                ("←→", "choose"),
                ("enter", "add row"),
                ("del", "remove row"),
                ("ctrl+s", "save"),
                ("esc", "cancel"),
            ],
        ));
        let inner = block.inner(box_area);
        frame.render_widget(block, box_area);
        let [body, _gap, preview, _gap2, buttons] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        let [nav, _rule, list] = Layout::horizontal([
            Constraint::Length(16),
            Constraint::Length(3),
            Constraint::Min(20),
        ])
        .areas(body);

        // Side nav: sections, the current one marked, and how many errors each has.
        let current = rows.get(self.focus).and_then(|r| r.field()).map(section_of);
        self.nav_hits.clear();
        let mut nav_lines = Vec::new();
        for (i, name) in SECTIONS.iter().enumerate() {
            let on = current == Some(i);
            let shown_errors = errors
                .iter()
                .filter(|e| {
                    section_of(e.field) == i && (self.tried || self.touched.contains(&e.field))
                })
                .count();
            let base = if on {
                Style::new().bg(t.accent_soft)
            } else {
                Style::new()
            };
            let mut spans = vec![
                Span::styled(if on { "▌ " } else { "  " }, base.fg(t.accent)),
                Span::styled(
                    fit(name, 9),
                    base.fg(if on { t.text } else { t.muted })
                        .add_modifier(if on {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            spans.push(if shown_errors > 0 {
                Span::styled(fit(&format!("✗ {shown_errors}"), 5), base.fg(t.err))
            } else {
                Span::styled(fit("", 5), base)
            });
            self.nav_hits.push((
                i,
                Rect::new(nav.x, nav.y + nav_lines.len() as u16, nav.width, 1),
            ));
            nav_lines.push(Line::from(spans));
            nav_lines.push(Line::default());
        }
        frame.render_widget(Paragraph::new(nav_lines), nav);
        for y in body.y..body.y + body.height {
            frame.render_widget(
                Span::styled("│", Style::new().fg(t.line)),
                Rect::new(nav.x + nav.width + 1, y, 1, 1),
            );
        }

        // Keep the focused row in view.
        let height = list.height as usize;
        let focus_line = items
            .iter()
            .position(|it| matches!(it, Item::Row(i) if *i == self.focus));
        if let Some(fl) = focus_line {
            // Show the section heading with its first row when scrolling up.
            let want_top = if fl > 0 && matches!(items[fl - 1], Item::Heading(_)) {
                fl - 1
            } else {
                fl
            };
            if want_top < self.scroll {
                self.scroll = want_top;
            } else if fl >= self.scroll + height {
                self.scroll = fl + 1 - height;
            }
        }
        self.scroll = self.scroll.min(items.len().saturating_sub(height));

        self.hits.clear();
        let label_w = 16;
        let value_w = 40usize.min(list.width.saturating_sub(label_w as u16 + 4) as usize);
        let mut lines = Vec::new();
        for (n, it) in items.iter().enumerate().skip(self.scroll).take(height) {
            let y = list.y + (n - self.scroll) as u16;
            lines.push(match it {
                Item::Heading(s) => Line::from(Span::styled(
                    SECTIONS[*s].to_uppercase(),
                    Style::new().fg(t.faint).add_modifier(Modifier::BOLD),
                )),
                Item::Blank => Line::default(),
                Item::Row(i) => {
                    self.hits.push((*i, Rect::new(list.x, y, list.width, 1)));
                    self.row_line(rows[*i], *i == self.focus, t, label_w, value_w, &errors)
                }
            });
        }
        frame.render_widget(Paragraph::new(lines), list);

        let (text, style) = match self.preview() {
            Err(n) => (
                format!("Fix {n} field{} to save", if n == 1 { "" } else { "s" }),
                Style::new().fg(t.err),
            ),
            Ok(None) => ("No changes yet".to_owned(), Style::new().fg(t.faint)),
            Ok(Some(cmd)) => (format!("$ {cmd}"), Style::new().fg(t.accent)),
        };
        let label = if self.original.is_some() {
            "Saving runs  "
        } else {
            "Creating runs  "
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(label, Style::new().fg(t.faint)),
                Span::styled(text, style),
            ])),
            preview,
        );

        let save_i = rows.len() - 2;
        let save_focused = self.focus == save_i;
        let cancel_focused = self.focus == save_i + 1;
        let save = Span::styled(
            if self.original.is_some() {
                "  Save changes  "
            } else {
                "  Create agent  "
            },
            Style::new()
                .fg(t.on_accent)
                .bg(t.accent_strong)
                .add_modifier(if save_focused {
                    Modifier::BOLD | Modifier::UNDERLINED
                } else {
                    Modifier::BOLD
                }),
        );
        let cancel = Span::styled(
            "  Cancel  ",
            Style::new()
                .fg(t.text)
                .bg(t.selected)
                .add_modifier(if cancel_focused {
                    Modifier::BOLD | Modifier::UNDERLINED
                } else {
                    Modifier::empty()
                }),
        );
        let save_w = save.width() as u16;
        let cancel_w = cancel.width() as u16;
        self.hits
            .push((save_i, Rect::new(buttons.x, buttons.y, save_w, 1)));
        self.hits.push((
            save_i + 1,
            Rect::new(buttons.x + save_w + 2, buttons.y, cancel_w, 1),
        ));
        let marker =
            |on: bool| Span::styled(if on { " ‹" } else { "  " }, Style::new().fg(t.accent));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                save,
                marker(save_focused),
                cancel,
                marker(cancel_focused),
            ])),
            buttons,
        );
    }

    fn row_line(
        &self,
        row: Row,
        focused: bool,
        t: &Theme,
        label_w: usize,
        value_w: usize,
        errors: &[FieldError],
    ) -> Line<'static> {
        let Some(field) = row.field() else {
            return Line::default();
        };
        // The label shows on a field's first row only.
        let first = match row {
            Row::Item(_, i) => i == 0,
            Row::Add(f) => self.draft.list(f).is_empty(),
            _ => true,
        };
        let marker = if focused { "▌ " } else { "  " };
        let label = if first { field.label() } else { "" };
        let mut spans = vec![
            Span::styled(marker.to_owned(), Style::new().fg(t.accent)),
            Span::styled(
                fit(label, label_w),
                Style::new().fg(if focused { t.text } else { t.muted }),
            ),
        ];
        let value_style = if focused {
            Style::new().fg(t.text).bg(t.selected)
        } else {
            Style::new().fg(t.text)
        };
        let caret = if focused { "▏" } else { " " };
        match row {
            Row::Field(f) if f.is_choice() => {
                spans.extend(self.choice_spans(f, focused, t, value_w));
            }
            Row::Field(f) if f.path() == "name" && self.original.is_some() => {
                spans.push(Span::styled(
                    fit(&format!("{} (fixed)", self.draft.get(f)), value_w),
                    Style::new().fg(t.muted),
                ));
            }
            Row::Field(f) => {
                let text = self.draft.get(f);
                if text.is_empty() && !focused {
                    spans.push(Span::styled(
                        fit(f.hint(), value_w),
                        Style::new().fg(t.faint),
                    ));
                } else {
                    spans.push(Span::styled(
                        fit(&format!("{text}{caret}"), value_w),
                        value_style,
                    ));
                }
            }
            Row::Item(f, i) => {
                let text = &self.draft.list(f)[i];
                spans.push(Span::styled(
                    fit(&format!("{text}{caret}"), value_w),
                    value_style,
                ));
            }
            Row::Add(f) => {
                let noun = f.noun();
                let style = if focused {
                    Style::new().fg(t.text).bg(t.selected)
                } else {
                    Style::new().fg(t.faint)
                };
                spans.push(Span::styled(fit(&format!("+ add {noun}"), value_w), style));
            }
            _ => {}
        }
        if let Some(e) = self.error_for(row, errors) {
            spans.push(Span::styled(format!("  ✗ {e}"), Style::new().fg(t.err)));
        } else if focused {
            let hint = match row {
                Row::Item(f, _) => format!("{} · backspace on empty removes", f.hint()),
                _ => field.hint().to_owned(),
            };
            spans.push(Span::styled(format!("  {hint}"), Style::new().fg(t.faint)));
        }
        Line::from(spans)
    }

    /// Choices with a few values show them all, radio style (● picked, ○ not), so the
    /// pick reads without colour. The harness shows one value with its state.
    fn choice_spans(&self, f: Field, focused: bool, t: &Theme, width: usize) -> Vec<Span<'static>> {
        let current = self.draft.get(f).to_owned();
        if f.path() == "harness" {
            let state = match self.harnesses.iter().find(|(id, _)| *id == current) {
                Some((_, true)) => "installed",
                Some((_, false)) => "not installed",
                None => "none",
            };
            let text = if focused {
                format!("‹ {current} › {state}")
            } else {
                format!("{current}  {state}")
            };
            return vec![Span::styled(fit(&text, width), Style::new().fg(t.text))];
        }
        let options = f.0.choices;
        // Too many to show side by side: one value, cycled.
        if options.iter().map(|o| o.chars().count() + 4).sum::<usize>() > width {
            let text = if focused {
                format!("‹ {current} ›")
            } else {
                current
            };
            return vec![Span::styled(
                fit(&text, width),
                Style::new().fg(t.text).add_modifier(Modifier::BOLD),
            )];
        }
        let mut spans = Vec::new();
        let mut used = 0;
        for &o in options {
            let picked = o == current;
            let text = format!("{} {o}  ", if picked { "●" } else { "○" });
            used += text.chars().count();
            let mut style = Style::new().fg(if picked { t.text } else { t.faint });
            if picked {
                style = style.add_modifier(Modifier::BOLD);
                if focused {
                    style = style.bg(t.selected);
                }
            }
            spans.push(Span::styled(text, style));
        }
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dash::source::{DemoSource, Source};
    use crate::dash::spec::CLI;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typing(form: &mut Form, text: &str) {
        for c in text.chars() {
            form.on_key(key(KeyCode::Char(c)));
        }
    }

    fn field(path: &str) -> Field {
        Field::by_path(path).unwrap()
    }

    #[test]
    fn creating_needs_a_name_and_folder_and_renders_the_command() {
        let src = DemoSource::new();
        let mut form = Form::create(src.snapshot());
        assert!(
            matches!(form.save(), Outcome::Stay),
            "empty name and folder"
        );
        typing(&mut form, "builder");
        form.on_key(key(KeyCode::Down)); // harness
        form.on_key(key(KeyCode::Down)); // folder
        typing(&mut form, "~/code/builder");
        form.on_key(key(KeyCode::Down)); // + add room
        form.on_key(key(KeyCode::Enter));
        typing(&mut form, "#builds");
        match form.save() {
            Outcome::Save(action, cmd) => {
                let Action::Create(spec) = *action else {
                    panic!("expected a create")
                };
                assert_eq!(spec.rooms, vec!["#builds".to_owned()]);
                assert!(spec.dir.starts_with('/'), "the folder is sent absolute");
                assert_eq!(
                    cmd,
                    format!(
                        "{CLI} agent create builder --harness claude-code --dir ~/code/builder --room '#builds'"
                    )
                );
            }
            _ => panic!("expected a valid create"),
        }
    }

    #[test]
    fn editing_reports_only_the_change() {
        let src = DemoSource::new();
        let reviewer = src.snapshot().agent("reviewer").unwrap().spec.clone();
        let mut form = Form::edit(src.snapshot(), &reviewer);
        assert!(matches!(form.save(), Outcome::Unchanged));
        form.draft.set(field("network"), "full");
        form.draft.list_mut(field("mounts")).push("~/data".into());
        match form.save() {
            Outcome::Save(action, cmd) => {
                assert!(matches!(*action, Action::Update(_)));
                assert_eq!(
                    cmd,
                    format!("{CLI} agent update reviewer --network full --mount ~/data")
                );
            }
            _ => panic!("expected an update"),
        }
    }

    #[test]
    fn every_protocol_field_is_a_row() {
        let src = DemoSource::new();
        let form = Form::create(src.snapshot());
        let rows = form.rows();
        for f in Field::all() {
            assert!(
                rows.iter().any(|r| r.field() == Some(f)),
                "no row for {}",
                f.path()
            );
        }
    }

    #[test]
    fn errors_show_after_touching_and_backspace_removes_empty_rows() {
        let src = DemoSource::new();
        let reviewer = src.snapshot().agent("reviewer").unwrap().spec.clone();
        let mut form = Form::edit(src.snapshot(), &reviewer);
        let rooms_at = form
            .rows()
            .iter()
            .position(|r| *r == Row::Item(field("rooms"), 0))
            .unwrap();
        form.focus = rooms_at;
        for _ in 0.."#acme-web".len() {
            form.on_key(key(KeyCode::Backspace));
        }
        typing(&mut form, "a b");
        let errors = form.validate().unwrap_err();
        assert_eq!(
            form.error_for(Row::Item(field("rooms"), 0), &errors)
                .as_deref(),
            Some("no spaces")
        );
        for _ in 0..3 {
            form.on_key(key(KeyCode::Backspace));
        }
        form.on_key(key(KeyCode::Backspace)); // empty now: the row goes
        assert_eq!(form.draft.list(field("rooms")), ["#reviews".to_owned()]);
    }
}
