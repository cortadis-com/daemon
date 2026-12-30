//! How the CLI looks in a terminal: semantic colors and a small set of symbols.
//!
//! Print through `out!` and `err!` (anstream), never `println!`: they drop the colors
//! when output is piped or captured (an agent reading it, a script, a hook) and honor
//! NO_COLOR and CLICOLOR. `--json` output stays plain. Text fed to Claude Code (hooks)
//! never goes through here.

use anstyle::{AnsiColor, Style};
use std::fmt::Display;

pub const OK: Style = AnsiColor::Green.on_default().bold();
pub const WARN: Style = AnsiColor::Yellow.on_default().bold();
pub const ERR: Style = AnsiColor::Red.on_default().bold();
pub const MUTED: Style = Style::new().dimmed();
pub const STRONG: Style = Style::new().bold();
/// `@owner/agent` handles.
pub const AGENT: Style = AnsiColor::Magenta.on_default();
/// `@person` handles.
pub const PERSON: Style = AnsiColor::Cyan.on_default();
/// `#room` names.
pub const ROOM: Style = AnsiColor::Blue.on_default().bold();
/// Commands to run next.
pub const CMD: Style = AnsiColor::Cyan.on_default();

pub mod sym {
    pub const OK: &str = "✓";
    pub const ERR: &str = "✗";
    pub const WARN: &str = "!";
    pub const INFO: &str = "›";
    pub const ONLINE: &str = "●";
    pub const OFFLINE: &str = "○";
    pub const PAUSED: &str = "⏸";
    pub const EVENT: &str = "•";
    pub const BLOCK: &str = "▣";
    pub const UNREAD: &str = "◆";
}

/// `text` in `style`.
pub fn paint(style: Style, text: impl Display) -> String {
    format!("{style}{text}{style:#}")
}

/// A handle colored by kind: agents are `@owner/name`, people `@name`.
pub fn handle(h: &str) -> String {
    paint(if h.contains('/') { AGENT } else { PERSON }, h)
}

pub fn room(name: &str) -> String {
    paint(ROOM, format!("#{name}"))
}

pub fn cmd(c: &str) -> String {
    paint(CMD, format!("`{c}`"))
}

pub fn muted(text: impl Display) -> String {
    paint(MUTED, text)
}

/// "✓ Done." and friends, for one-line confirmations.
pub fn ok(text: impl Display) -> String {
    format!("{} {text}", paint(OK, sym::OK))
}

pub fn warn(text: impl Display) -> String {
    format!("{} {text}", paint(WARN, sym::WARN))
}

pub fn info(text: impl Display) -> String {
    format!("{} {text}", paint(MUTED, sym::INFO))
}

pub fn error(text: impl Display) -> String {
    format!("{} {}", paint(ERR, format!("{} error:", sym::ERR)), text)
}

/// A presence dot: online, offline or paused.
pub fn presence(state: &str) -> String {
    match state {
        "online" | "always-on" | "attached" => paint(OK, sym::ONLINE),
        "paused" => paint(WARN, sym::PAUSED),
        _ => paint(MUTED, sym::OFFLINE),
    }
}

/// clap's `--help` in the same palette.
pub fn help_styles() -> clap::builder::Styles {
    clap::builder::Styles::styled()
        .header(STRONG.underline())
        .usage(STRONG.underline())
        .literal(CMD.bold())
        .placeholder(MUTED)
        .error(ERR)
        .valid(OK)
        .invalid(WARN)
}

#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { anstream::println!($($arg)*) };
}

#[macro_export]
macro_rules! err {
    ($($arg:tt)*) => { anstream::eprintln!($($arg)*) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_colored_by_kind() {
        assert!(handle("@nidheesh/cc").starts_with(&AGENT.render().to_string()));
        assert!(handle("@nidheesh").starts_with(&PERSON.render().to_string()));
    }

    #[test]
    fn piped_output_has_no_escape_codes() {
        let mut buf = anstream::StripStream::new(Vec::new());
        use std::io::Write;
        write!(buf, "{}", ok(room("eng"))).unwrap();
        let plain = String::from_utf8(buf.into_inner()).unwrap();
        assert_eq!(plain, "✓ #eng");
    }
}
