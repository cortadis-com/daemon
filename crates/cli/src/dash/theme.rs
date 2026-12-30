//! The design tokens as far as a terminal allows: the Radix gray scale, one indigo
//! accent, and the step-11 status colours (text-safe on step 1 and 2), light and dark.
//! Colours are true colour; every status also carries a word and a symbol, so nothing depends on colour alone.

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub mode: Mode,
    /// gray1: the app background.
    pub bg: Color,
    /// gray2: overlays (forms, help).
    pub raised: Color,
    /// gray4: the selected row.
    pub selected: Color,
    /// gray6: panel borders and separators.
    pub line: Color,
    /// gray8: the focused panel's border.
    pub line_focus: Color,
    /// gray9: hints, placeholders.
    pub faint: Color,
    /// gray11: secondary text.
    pub muted: Color,
    /// gray12: primary text.
    pub text: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
    pub info: Color,
    /// indigo11: accent text (selection bar, active tab, prompts).
    pub accent: Color,
    /// indigo9: solid accent (mode pill, primary button).
    pub accent_strong: Color,
    /// indigo3: the selected row's tint.
    pub accent_soft: Color,
    /// Text on `accent_strong`.
    pub on_accent: Color,
}

const fn hex(rgb: u32) -> Color {
    Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

impl Theme {
    pub const LIGHT: Theme = Theme {
        mode: Mode::Light,
        bg: hex(0xfcfcfc),
        raised: hex(0xf9f9f9),
        selected: hex(0xe8e8e8),
        line: hex(0xd9d9d9),
        line_focus: hex(0xbbbbbb),
        faint: hex(0x8d8d8d),
        muted: hex(0x646464),
        text: hex(0x202020),
        ok: hex(0x218358),
        warn: hex(0xab6400),
        err: hex(0xce2c31),
        info: hex(0x0d74ce),
        accent: hex(0x3a5bc7),
        accent_strong: hex(0x3e63dd),
        accent_soft: hex(0xedf2fe),
        on_accent: hex(0xffffff),
    };

    pub const DARK: Theme = Theme {
        mode: Mode::Dark,
        bg: hex(0x111111),
        raised: hex(0x191919),
        selected: hex(0x2a2a2a),
        line: hex(0x3a3a3a),
        line_focus: hex(0x606060),
        faint: hex(0x6e6e6e),
        muted: hex(0xb4b4b4),
        text: hex(0xeeeeee),
        ok: hex(0x3dd68c),
        warn: hex(0xffca16),
        err: hex(0xff9592),
        info: hex(0x70b8ff),
        accent: hex(0x9eb1ff),
        accent_strong: hex(0x3e63dd),
        accent_soft: hex(0x182449),
        on_accent: hex(0xffffff),
    };

    pub fn of(mode: Mode) -> Theme {
        match mode {
            Mode::Light => Self::LIGHT,
            Mode::Dark => Self::DARK,
        }
    }

    pub fn toggled(self) -> Theme {
        Self::of(if self.mode == Mode::Dark {
            Mode::Light
        } else {
            Mode::Dark
        })
    }
}

/// The terminal's background, from `COLORFGBG` ("fg;bg", set by many terminals) when
/// present. Dark otherwise, since most terminals are.
pub fn detect() -> Mode {
    detect_from(std::env::var("COLORFGBG").ok().as_deref())
}

fn detect_from(colorfgbg: Option<&str>) -> Mode {
    match colorfgbg
        .and_then(|v| v.rsplit(';').next())
        .and_then(|bg| bg.parse::<u8>().ok())
    {
        // ANSI 7 (white) and 9..15 (bright) are light backgrounds; 0..6 and 8 dark.
        Some(7) | Some(9..=15) => Mode::Light,
        _ => Mode::Dark,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_background_from_colorfgbg() {
        assert_eq!(detect_from(Some("0;15")), Mode::Light);
        assert_eq!(detect_from(Some("15;0")), Mode::Dark);
        assert_eq!(detect_from(Some("12;7")), Mode::Light);
        assert_eq!(detect_from(Some("default;default")), Mode::Dark);
        assert_eq!(detect_from(None), Mode::Dark);
    }
}
