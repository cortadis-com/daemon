//! The command palette (ctrl+p): every action in one filterable list, each with its key
//! and the CLI command that does the same.

use super::source::Action;
use super::theme::Theme;
use super::widgets::{centered, fit, hints, modal};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

/// What picking an item does. Most items are one `Action`; the rest open something.
#[derive(Clone, Debug)]
pub enum Cmd {
    Act(Box<Action>),
    Edit,
    New,
    Join,
    Leave,
    Attach,
    Shell,
    Decisions,
    Theme,
    Help,
    Quit,
    /// Select this agent in the sidebar.
    Agent(usize),
    /// Delete the selected agent, after asking.
    Remove,
    /// Store a sign-in token for this harness.
    Login(String),
    /// Run one of your other Cortadis agents on this machine, after asking.
    RunHere(String),
    /// Review and accept changed git settings, after asking.
    TrustGit(String),
}

#[derive(Clone, Debug)]
pub struct Item {
    pub label: String,
    pub key: &'static str,
    pub cli: Option<String>,
    pub cmd: Cmd,
}

pub enum Outcome {
    Stay,
    Close,
    Run(Cmd),
}

pub struct Palette {
    pub query: String,
    pub sel: usize,
    items: Vec<Item>,
    hits: Vec<(usize, Rect)>,
}

/// A subsequence match, case-insensitive. Lower scores are better: matches at the start
/// of a word and runs of adjacent letters win.
pub fn score(query: &str, label: &str) -> Option<usize> {
    let label: Vec<char> = label.to_lowercase().chars().collect();
    let mut score = 0;
    let mut at = 0;
    let mut last: Option<usize> = None;
    for q in query.to_lowercase().chars().filter(|c| !c.is_whitespace()) {
        let i = (at..label.len()).find(|&i| label[i] == q)?;
        let word_start = i == 0 || !label[i - 1].is_alphanumeric();
        score += match last {
            Some(l) if l + 1 == i => 0,
            _ if word_start => 1,
            _ => 3 + (i - at),
        };
        last = Some(i);
        at = i + 1;
    }
    Some(score)
}

impl Palette {
    pub fn new(items: Vec<Item>) -> Self {
        Self {
            query: String::new(),
            sel: 0,
            items,
            hits: Vec::new(),
        }
    }

    /// The items matching the query, best first; ties keep their listed order.
    pub fn visible(&self) -> Vec<&Item> {
        let mut scored: Vec<(usize, usize, &Item)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| score(&self.query, &item.label).map(|s| (s, i, item)))
            .collect();
        scored.sort_by_key(|(s, i, _)| (*s, *i));
        scored.into_iter().map(|(_, _, item)| item).collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        let n = self.visible().len();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Char('p') if ctrl => return Outcome::Close,
            KeyCode::Up => self.sel = self.sel.saturating_sub(1),
            KeyCode::Char('k') if ctrl => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('j') if ctrl => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Enter => {
                return match self.visible().get(self.sel) {
                    Some(item) => Outcome::Run(item.cmd.clone()),
                    None => Outcome::Stay,
                };
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.sel = 0;
            }
            KeyCode::Char(c) if !ctrl => {
                self.query.push(c);
                self.sel = 0;
            }
            _ => {}
        }
        Outcome::Stay
    }

    pub fn on_click(&mut self, x: u16, y: u16) -> Outcome {
        match self.hits.iter().find(|(_, r)| r.contains((x, y).into())) {
            Some((i, _)) => {
                self.sel = *i;
                match self.visible().get(*i) {
                    Some(item) => Outcome::Run(item.cmd.clone()),
                    None => Outcome::Stay,
                }
            }
            None => Outcome::Stay,
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, t: &Theme, area: Rect) {
        let visible: Vec<Item> = self.visible().into_iter().cloned().collect();
        let list_h = visible.len().clamp(1, 14) as u16;
        let mut box_area = centered(area, 96, list_h + 5);
        // Sits in the upper third, like an editor's palette.
        box_area.y = area.y + (area.height.saturating_sub(box_area.height) / 4);
        frame.render_widget(Clear, box_area);
        let block = modal(t, "Commands").title_bottom(hints(
            t,
            &[("↑↓", "select"), ("enter", "run"), ("esc", "close")],
        ));
        let inner = block.inner(box_area);
        frame.render_widget(block, box_area);

        let input = if self.query.is_empty() {
            Line::from(vec![
                Span::styled("› ", Style::new().fg(t.accent)),
                Span::styled(
                    "Type a command or an agent's name",
                    Style::new().fg(t.faint),
                ),
            ])
        } else {
            Line::from(vec![
                Span::styled("› ", Style::new().fg(t.accent)),
                Span::styled(format!("{}▏", self.query), Style::new().fg(t.text)),
            ])
        };
        frame.render_widget(input, Rect::new(inner.x, inner.y, inner.width, 1));
        frame.render_widget(
            Line::from(Span::styled(
                "─".repeat(inner.width as usize),
                Style::new().fg(t.line),
            )),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );

        self.sel = self.sel.min(visible.len().saturating_sub(1));
        let list = Rect::new(
            inner.x,
            inner.y + 2,
            inner.width,
            inner.height.saturating_sub(2),
        );
        let skip = (self.sel + 1).saturating_sub(list.height as usize);
        self.hits.clear();
        if visible.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "No command matches.",
                    Style::new().fg(t.faint),
                )),
                list,
            );
            return;
        }
        let w = inner.width as usize;
        let label_w = 36;
        let key_w = 8;
        let cli_w = w.saturating_sub(label_w + key_w + 2);
        let mut lines = Vec::new();
        for (i, item) in visible
            .iter()
            .enumerate()
            .skip(skip)
            .take(list.height as usize)
        {
            let sel = i == self.sel;
            let base = if sel {
                Style::new().bg(t.accent_soft)
            } else {
                Style::new()
            };
            self.hits.push((
                i,
                Rect::new(list.x, list.y + (i - skip) as u16, list.width, 1),
            ));
            lines.push(Line::from(vec![
                Span::styled(if sel { "▌ " } else { "  " }, base.fg(t.accent)),
                Span::styled(
                    fit(&item.label, label_w),
                    base.fg(t.text).add_modifier(if sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
                Span::styled(fit(item.key, key_w), base.fg(t.muted)),
                Span::styled(
                    fit(
                        &item
                            .cli
                            .as_ref()
                            .map(|c| format!("$ {c}"))
                            .unwrap_or_default(),
                        cli_w,
                    ),
                    base.fg(t.faint),
                ),
            ]));
        }
        frame.render_widget(Paragraph::new(lines), list);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str) -> Item {
        Item {
            label: label.into(),
            key: "",
            cli: None,
            cmd: Cmd::Help,
        }
    }

    #[test]
    fn fuzzy_matching_prefers_word_starts_and_runs() {
        assert!(score("stp", "Stop reviewer").is_some());
        assert!(score("xyz", "Stop reviewer").is_none());
        assert!(
            score("rev", "Stop reviewer").unwrap()
                < score("rev", "Restart docs-writer (every version)").unwrap_or(usize::MAX)
        );
        let p = Palette {
            query: "rest".into(),
            sel: 0,
            items: vec![item("Start reviewer"), item("Restart reviewer")],
            hits: vec![],
        };
        assert_eq!(p.visible()[0].label, "Restart reviewer");
        let p = Palette {
            query: String::new(),
            sel: 0,
            items: vec![item("b"), item("a")],
            hits: vec![],
        };
        assert_eq!(
            p.visible().len(),
            2,
            "an empty query lists everything in order"
        );
    }
}
