//! The Decisions overlay (cortadis-com/daemon#15): everything agents are waiting on, one
//! at a time, answered with the options as buttons. Permissions and trust gates are
//! approve or deny; questions and plans have their own choices, a recommended one, and
//! often a free-text answer.

use super::source::{Action, Decision};
use super::theme::Theme;
use super::widgets::{centered, fit, hints, modal};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

pub enum Outcome {
    Stay,
    Close,
    Answer(Box<Action>),
}

pub struct Decide {
    /// Only this agent's decisions, when opened from its Decisions tab.
    pub agent: Option<String>,
    pub sel: usize,
    /// The highlighted choice; `choices.len()` is the free-text answer.
    pub choice: usize,
    /// Typing a free-text answer.
    pub text: Option<String>,
    list_hits: Vec<(usize, Rect)>,
    choice_hits: Vec<(usize, Rect)>,
}

/// The action a choice sends.
pub fn action_for(d: &Decision, choice: usize, text: Option<&str>) -> Option<Action> {
    if let Some(text) = text {
        return Some(Action::DecideText(d.id.clone(), text.to_owned()));
    }
    let c = d.choices.get(choice)?;
    // The demo's yes/no choices are `approve` and `deny`; the daemon's are option ids.
    Some(match (d.kind.is_yes_no(), c.value.as_str()) {
        (true, "approve") => Action::Approve(d.id.clone()),
        (true, "deny") => Action::Deny(d.id.clone()),
        (_, v) => Action::Decide(d.id.clone(), v.to_owned()),
    })
}

impl Decide {
    pub fn new(agent: Option<String>, decisions: &[Decision], start: usize) -> Self {
        let mut d = Self {
            agent,
            sel: start,
            choice: 0,
            text: None,
            list_hits: Vec::new(),
            choice_hits: Vec::new(),
        };
        d.reset_choice(decisions);
        d
    }

    pub fn shown<'a>(&self, all: &'a [Decision]) -> Vec<&'a Decision> {
        all.iter()
            .filter(|d| self.agent.as_ref().is_none_or(|a| *a == d.agent))
            .collect()
    }

    /// Back on the recommended choice (or the first) for the selected decision.
    fn reset_choice(&mut self, all: &[Decision]) {
        let shown = self.shown(all);
        self.sel = self.sel.min(shown.len().saturating_sub(1));
        self.choice = shown.get(self.sel).and_then(|d| d.recommended).unwrap_or(0);
        self.text = None;
    }

    /// After an answer: stay on the same slot (now the next decision), or close when none
    /// are left.
    pub fn after_answer(&mut self, all: &[Decision]) -> bool {
        self.reset_choice(all);
        !self.shown(all).is_empty()
    }

    fn choices_len(d: &Decision) -> usize {
        d.choices.len() + usize::from(d.free_text.is_some())
    }

    fn pick(&mut self, d: &Decision) -> Outcome {
        if self.choice == d.choices.len() && d.free_text.is_some() {
            self.text = Some(String::new());
            return Outcome::Stay;
        }
        action_for(d, self.choice, None).map_or(Outcome::Stay, |a| Outcome::Answer(Box::new(a)))
    }

    pub fn on_key(&mut self, key: KeyEvent, all: &[Decision]) -> Outcome {
        let shown = self.shown(all);
        let Some(d) = shown.get(self.sel).copied() else {
            return Outcome::Close;
        };
        if let Some(text) = self.text.as_mut() {
            match key.code {
                KeyCode::Esc => self.text = None,
                KeyCode::Enter if !text.trim().is_empty() => {
                    return action_for(d, 0, Some(text.trim()))
                        .map_or(Outcome::Stay, |a| Outcome::Answer(Box::new(a)));
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            }
            return Outcome::Stay;
        }
        let n = Self::choices_len(d);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.sel = self.sel.saturating_sub(1);
                self.reset_choice(all);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.sel = (self.sel + 1).min(shown.len().saturating_sub(1));
                self.reset_choice(all);
            }
            KeyCode::Left | KeyCode::BackTab => self.choice = (self.choice + n - 1) % n,
            KeyCode::Right | KeyCode::Tab => self.choice = (self.choice + 1) % n,
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < n {
                    self.choice = i;
                    return self.pick(d);
                }
            }
            KeyCode::Char('y') if d.kind.is_yes_no() => {
                return Outcome::Answer(Box::new(Action::Approve(d.id.clone())));
            }
            KeyCode::Char('n') if d.kind.is_yes_no() => {
                return Outcome::Answer(Box::new(Action::Deny(d.id.clone())));
            }
            KeyCode::Enter | KeyCode::Char(' ') => return self.pick(d),
            _ => {}
        }
        Outcome::Stay
    }

    pub fn on_click(&mut self, x: u16, y: u16, all: &[Decision]) -> Outcome {
        let pos = (x, y).into();
        if let Some((i, _)) = self.list_hits.iter().find(|(_, r)| r.contains(pos)) {
            self.sel = *i;
            self.reset_choice(all);
            return Outcome::Stay;
        }
        if let Some((i, _)) = self.choice_hits.iter().find(|(_, r)| r.contains(pos)) {
            self.choice = *i;
            if let Some(d) = self.shown(all).get(self.sel).copied() {
                return self.pick(d);
            }
        }
        Outcome::Stay
    }

    pub fn draw(&mut self, frame: &mut Frame, t: &Theme, area: Rect, all: &[Decision]) {
        let shown = self.shown(all);
        let box_area = centered(area, 108, 24);
        frame.render_widget(Clear, box_area);
        let title = match &self.agent {
            None => format!("Decisions · {} waiting", shown.len()),
            Some(a) => format!("Decisions · {a} · {} waiting", shown.len()),
        };
        let keys: &[(&str, &str)] = if self.text.is_some() {
            &[("type", "your answer"), ("enter", "send"), ("esc", "back")]
        } else {
            &[
                ("↑↓", "decision"),
                ("←→", "choice"),
                ("1-9", "pick"),
                ("enter", "answer"),
                ("esc", "close"),
            ]
        };
        let block = modal(t, &title).title_bottom(hints(t, keys));
        let inner = block.inner(box_area);
        frame.render_widget(block, box_area);
        self.list_hits.clear();
        self.choice_hits.clear();
        if shown.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Nothing waiting. Agents ask here when they need you.",
                    Style::new().fg(t.faint),
                )),
                inner,
            );
            return;
        }

        // The queue on the left, a thin rule, the selected decision on the right.
        let list_w = 36u16.min(inner.width / 3);
        let list = Rect::new(inner.x, inner.y, list_w, inner.height);
        let rule_x = inner.x + list_w + 1;
        let detail = Rect::new(
            rule_x + 2,
            inner.y,
            inner.width.saturating_sub(list_w + 3),
            inner.height,
        );
        for y in inner.y..inner.y + inner.height {
            frame.render_widget(
                Span::styled("│", Style::new().fg(t.line)),
                Rect::new(rule_x, y, 1, 1),
            );
        }

        let mut lines = Vec::new();
        for (i, d) in shown.iter().enumerate() {
            let sel = i == self.sel;
            let base = if sel {
                Style::new().bg(t.accent_soft)
            } else {
                Style::new()
            };
            let y = list.y + lines.len() as u16;
            lines.push(Line::from(vec![
                Span::styled(if sel { "▌" } else { " " }, base.fg(t.accent)),
                Span::styled(
                    format!("{} ", d.kind.symbol()),
                    base.fg(t.warn).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    fit(d.kind.label(), 11),
                    base.fg(t.text).add_modifier(if sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
                Span::styled(
                    fit(&d.agent, (list_w as usize).saturating_sub(18)),
                    base.fg(t.muted),
                ),
                Span::styled(fit(&d.age, 4), base.fg(t.faint)),
            ]));
            lines.push(Line::from(vec![
                Span::styled(if sel { "▌" } else { " " }, base.fg(t.accent)),
                Span::styled(
                    fit(
                        &format!("  {}", d.prompt),
                        (list_w as usize).saturating_sub(1),
                    ),
                    base.fg(t.faint),
                ),
            ]));
            self.list_hits
                .push((i, Rect::new(list.x, y, list.width, 2)));
            lines.push(Line::default());
        }
        frame.render_widget(Paragraph::new(lines), list);

        let d = shown[self.sel.min(shown.len() - 1)];
        let w = detail.width as usize;
        let mut lines = vec![
            Line::from(vec![
                Span::styled(
                    format!("{} {}", d.kind.symbol(), d.kind.label()),
                    Style::new().fg(t.warn).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  {} · {} · {}", d.agent, d.room, d.id),
                    Style::new().fg(t.muted),
                ),
            ]),
            Line::default(),
            Line::from(Span::styled(
                d.prompt.clone(),
                Style::new().fg(t.text).add_modifier(Modifier::BOLD),
            )),
            Line::default(),
        ];
        for c in &d.context {
            lines.push(Line::from(vec![
                Span::styled("┃ ", Style::new().fg(t.line_focus)),
                Span::styled(fit(c, w.saturating_sub(2)), Style::new().fg(t.text)),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("asked by {} · {} ago · {}", d.asked_by, d.age, d.timeout),
            Style::new().fg(t.faint),
        )));
        lines.push(Line::default());
        let choices_y = detail.y + lines.len() as u16;

        // Choices as buttons, wrapping onto a new row when they don't fit.
        let mut rows: Vec<Vec<Span>> = vec![vec![]];
        let mut x = 0usize;
        let mut row_i = 0u16;
        let n = Self::choices_len(d);
        for i in 0..n {
            let label = if i < d.choices.len() {
                d.choices[i].label.clone()
            } else {
                format!("{}…", d.free_text.clone().unwrap_or_default())
            };
            let rec = if d.recommended == Some(i) {
                " · recommended"
            } else {
                ""
            };
            let text = format!(" {} {label}{rec} ", i + 1);
            let tw = text.chars().count();
            if x + tw > w && x > 0 {
                rows.push(vec![]);
                row_i += 2;
                x = 0;
            }
            let on = i == self.choice;
            let style = if on {
                Style::new()
                    .fg(t.on_accent)
                    .bg(t.accent_strong)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(t.text).bg(t.selected)
            };
            self.choice_hits.push((
                i,
                Rect::new(detail.x + x as u16, choices_y + row_i, tw as u16, 1),
            ));
            let last = rows.len() - 1;
            rows[last].push(Span::styled(text, style));
            rows[last].push(Span::raw("  "));
            x += tw + 2;
        }
        for (i, r) in rows.into_iter().enumerate() {
            if i > 0 {
                lines.push(Line::default());
            }
            lines.push(Line::from(r));
        }
        lines.push(Line::default());
        if let Some(text) = &self.text {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{}  ", d.free_text.clone().unwrap_or_default()),
                    Style::new().fg(t.faint),
                ),
                Span::styled(
                    fit(&format!("{text}▏"), w.saturating_sub(20)),
                    Style::new().fg(t.text).bg(t.selected),
                ),
            ]));
            lines.push(Line::default());
        }
        let preview = action_for(
            d,
            self.choice,
            self.text.as_deref().filter(|s| !s.is_empty()),
        )
        .map(|a| a.command())
        .unwrap_or_else(|| format!("{} decide {} --text '…'", super::spec::CLI, d.id));
        lines.push(Line::from(vec![
            Span::styled("Same as  ", Style::new().fg(t.faint)),
            Span::styled(format!("$ {preview}"), Style::new().fg(t.accent)),
        ]));
        frame.render_widget(Paragraph::new(lines), detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dash::source::{DemoSource, Source};
    use crossterm::event::KeyModifiers;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    #[test]
    fn each_kind_answers_with_its_own_command() {
        let src = DemoSource::new();
        let all = &src.snapshot().decisions;
        let cmd = |i: usize, c: usize, text: Option<&str>| {
            action_for(&all[i], c, text).unwrap().command().replacen(
                super::super::spec::CLI,
                "cortadis",
                1,
            )
        };
        assert_eq!(cmd(0, 0, None), "cortadis approve dec_01");
        assert_eq!(cmd(0, 1, None), "cortadis deny dec_01");
        assert_eq!(cmd(1, 0, None), "cortadis decide dec_02 homebrew");
        assert_eq!(
            cmd(2, 0, Some("skip step 2")),
            "cortadis decide dec_03 --text 'skip step 2'"
        );
        assert_eq!(cmd(3, 1, None), "cortadis deny dec_04");
    }

    #[test]
    fn starts_on_the_recommended_choice_and_takes_free_text() {
        let src = DemoSource::new();
        let all = &src.snapshot().decisions;
        let mut d = Decide::new(None, all, 1);
        assert_eq!(d.choice, 0, "Homebrew is recommended");
        d.on_key(key(KeyCode::Char('4')), all); // "Something else…"
        assert!(d.text.is_some());
        for c in "nix".chars() {
            d.on_key(key(KeyCode::Char(c)), all);
        }
        match d.on_key(key(KeyCode::Enter), all) {
            Outcome::Answer(a) => assert_eq!(
                a.command(),
                format!("{} decide dec_02 --text nix", super::super::spec::CLI)
            ),
            _ => panic!("expected an answer"),
        }
        let mut per_agent = Decide::new(Some("reviewer".into()), all, 0);
        assert_eq!(per_agent.shown(all).len(), 2);
        assert!(
            matches!(per_agent.on_key(key(KeyCode::Char('y')), all), Outcome::Answer(a) if matches!(*a, Action::Approve(_)))
        );
    }
}
