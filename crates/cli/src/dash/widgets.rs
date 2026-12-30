//! Small drawing helpers shared by the dashboard and its overlays: the modal frame,
//! section headings, key hints, status labels, and fitting text to a column.

use super::source::Status;
use super::theme::Theme;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A modal: rounded, raised a step above the page, title in the border. The main view
/// itself has no boxes; only overlays get one.
pub fn modal<'a>(t: &Theme, title: &str) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(t.line_focus))
        .style(Style::new().bg(t.raised).fg(t.text))
        .padding(Padding::new(2, 2, 1, 0))
        .title(Span::styled(
            format!(" {title} "),
            Style::new().fg(t.text).add_modifier(Modifier::BOLD),
        ))
}

/// A small section heading: uppercase, dim, with an optional count after it.
pub fn heading(t: &Theme, text: &str, count: Option<String>, width: usize) -> Line<'static> {
    let count = count.unwrap_or_default();
    let gap = width.saturating_sub(text.chars().count() + count.chars().count());
    Line::from(vec![
        Span::styled(
            text.to_uppercase(),
            Style::new().fg(t.faint).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(gap)),
        Span::styled(count, Style::new().fg(t.faint)),
    ])
}

/// `s` in exactly `width` columns: cut with an ellipsis when too long, padded when short.
pub fn fit(s: &str, width: usize) -> String {
    if s.width() <= width {
        return format!("{s}{}", " ".repeat(width - s.width()));
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width - 1 {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    used += 1;
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

/// A `w` by `h` box centred in `area`, clamped to it.
pub fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

/// The symbol and word for an agent's status, in its colour.
pub fn status_text(status: Status) -> &'static str {
    match status {
        Status::Running => "● running",
        Status::Starting => "◐ starting",
        Status::Queued => "◌ queued",
        Status::Stopped => "○ stopped",
        Status::Failed => "✗ failed",
        Status::Paused => "‖ paused",
    }
}

pub fn status_style(t: &Theme, status: Status) -> Style {
    Style::new().fg(match status {
        Status::Running => t.ok,
        Status::Starting | Status::Queued => t.info,
        Status::Stopped => t.muted,
        Status::Failed => t.err,
        Status::Paused => t.warn,
    })
}

/// `key label` pairs for a hint line: keys bright, labels dim, spaced apart.
pub fn hints(t: &Theme, pairs: &[(&str, &str)]) -> Line<'static> {
    hint_spans(t, pairs).into()
}

pub fn hint_spans(t: &Theme, pairs: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (key, label)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled((*key).to_owned(), Style::new().fg(t.text)));
        spans.push(Span::styled(format!(" {label}"), Style::new().fg(t.faint)));
    }
    spans.push(Span::raw(" "));
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_pads_and_cuts_by_display_width() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("~/code/acme-web", 15), "~/code/acme-web");
        assert_eq!(fit("x", 0), "");
    }
}
