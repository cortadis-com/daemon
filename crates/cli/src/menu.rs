//! A small checklist in the terminal: ↑/↓ (or j/k) to move, space to toggle, `a` for
//! all or none, Enter to confirm, Esc/q/Ctrl-C to cancel. Only for a real terminal;
//! callers check that first. Raw mode comes from termios through libc (already a
//! dependency), and the terminal is restored however the menu ends.

use crate::ui;
use std::io::Write;

pub struct Item {
    pub label: String,
    /// Shown dimmed after the label.
    pub detail: String,
    pub checked: bool,
}

/// Raw mode for stdin until dropped: keys arrive one at a time, unechoed, and Ctrl-C
/// arrives as a key instead of a signal, so the terminal is always put back.
struct Raw(libc::termios);

impl Raw {
    fn enable() -> std::io::Result<Self> {
        // SAFETY: tcgetattr/tcsetattr on stdin with a termios we own.
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut original) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self(original))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // Show the cursor again and restore the settings read in `enable`, on every exit.
        let _ = write!(std::io::stderr(), "\x1b[?25h");
        // SAFETY: restores the settings read in `enable`.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.0);
        }
    }
}

fn read_byte() -> Option<u8> {
    let mut b = 0u8;
    // SAFETY: one byte into a local.
    let n = unsafe { libc::read(0, (&mut b as *mut u8).cast(), 1) };
    (n == 1).then_some(b)
}

/// A byte if one arrives within `ms`: tells a lone Esc from an arrow key's sequence.
fn read_byte_within(ms: i32) -> Option<u8> {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll on one fd we own.
    let ready = unsafe { libc::poll(&mut fd, 1, ms) };
    if ready == 1 { read_byte() } else { None }
}

enum Key {
    Up,
    Down,
    Toggle,
    All,
    Confirm,
    Cancel,
    Other,
}

fn key() -> Key {
    match read_byte() {
        None | Some(3) | Some(b'q') => Key::Cancel, // EOF, Ctrl-C, q
        Some(b'\r' | b'\n') => Key::Confirm,
        Some(b' ' | b'x') => Key::Toggle,
        Some(b'a') => Key::All,
        Some(b'k') => Key::Up,
        Some(b'j') => Key::Down,
        Some(0x1b) => match read_byte_within(30) {
            None => Key::Cancel, // a lone Esc
            Some(b'[' | b'O') => match read_byte_within(30) {
                Some(b'A') => Key::Up,
                Some(b'B') => Key::Down,
                _ => Key::Other,
            },
            Some(_) => Key::Other,
        },
        Some(_) => Key::Other,
    }
}

fn draw(out: &mut impl Write, title: &str, items: &[Item], cursor: usize) -> std::io::Result<()> {
    writeln!(out, "\x1b[2K{}", ui::paint(ui::STRONG, title))?;
    for (i, item) in items.iter().enumerate() {
        let pointer = if i == cursor {
            ui::paint(ui::CMD, "›")
        } else {
            " ".to_owned()
        };
        let check = if item.checked {
            ui::paint(ui::OK, "◉")
        } else {
            ui::muted("○")
        };
        let label = if i == cursor {
            ui::paint(ui::STRONG, format!("{:<12}", item.label))
        } else {
            format!("{:<12}", item.label)
        };
        writeln!(
            out,
            "\x1b[2K {pointer} {check} {label} {}",
            ui::muted(&item.detail)
        )?;
    }
    writeln!(
        out,
        "\x1b[2K{}",
        ui::muted("  ↑/↓ move · space toggle · a all/none · enter confirm · esc cancel")
    )?;
    out.flush()
}

/// The final choice, or None when cancelled.
pub fn checklist(title: &str, mut items: Vec<Item>) -> anyhow::Result<Option<Vec<bool>>> {
    let _raw = Raw::enable()?;
    let mut out = anstream::stderr();
    let lines = items.len() + 2;
    write!(out, "\x1b[?25l")?; // hide the cursor while drawing
    let mut cursor = 0;
    let result = loop {
        draw(&mut out, title, &items, cursor)?;
        let choice = match key() {
            Key::Up => {
                cursor = cursor.checked_sub(1).unwrap_or(items.len() - 1);
                None
            }
            Key::Down => {
                cursor = (cursor + 1) % items.len();
                None
            }
            Key::Toggle => {
                items[cursor].checked = !items[cursor].checked;
                None
            }
            Key::All => {
                let all = items.iter().all(|i| i.checked);
                items.iter_mut().for_each(|i| i.checked = !all);
                None
            }
            Key::Confirm => Some(Some(items.iter().map(|i| i.checked).collect())),
            Key::Cancel => Some(None),
            Key::Other => None,
        };
        if let Some(done) = choice {
            break done;
        }
        write!(out, "\x1b[{lines}A")?; // back to the top, then redraw in place
    };
    out.flush()?;
    Ok(result)
}
