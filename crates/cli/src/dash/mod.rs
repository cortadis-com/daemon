//! `cortadis ui`: the daemon's terminal dashboard (cortadis-com/cortadis#372).
//!
//! The parts:
//! - `spec`: the protocol's agent spec as the form edits it (built from its `FIELDS`),
//!   validation, the patch an edit sends, and the equivalent CLI commands.
//! - `source`: the `Snapshot` the view reads, the `Action`s it sends, the `Source` trait,
//!   and `DemoSource` (`--demo`, made-up data).
//! - `live`: `DaemonSource`, the same interface over the daemon's local API and events.
//! - `view`, `form`, `palette`, `decide`, `widgets`, `theme`: drawing and input only.
//! - `intro`: the spinning logo on launch.
//!
//! The loop is event driven: a thread reads the terminal, the daemon connection's reader
//! wakes the loop when an event arrives, and both land on one channel the loop sleeps on.
//! Timers only run for the demo's made-up activity and for reconnecting.

mod decide;
mod form;
mod intro;
mod live;
mod palette;
mod source;
mod spec;
mod theme;
mod view;
mod widgets;

use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use ratatui::DefaultTerminal;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

pub use theme::Mode;

const CLI_BIN: &str = cortadis_daemon_protocol::FLAVOR.cli_bin;

/// The intro's frame time: about 40 fps.
const FRAME: Duration = Duration::from_millis(25);

pub struct Opts {
    pub demo: bool,
    pub mode: Option<Mode>,
    pub no_intro: bool,
    /// `--daemon-socket`, when given.
    pub socket: Option<PathBuf>,
    /// Who is signed in to the CLI, for the machine panel.
    pub account: String,
    /// The server this build talks to.
    pub server: String,
}

/// What wakes the main loop.
enum Wake {
    Input(Event),
    /// The daemon sent something.
    Daemon,
}

pub fn run(o: Opts) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        anyhow::bail!("the dashboard needs a terminal. Run it without piping its output.");
    }
    let theme = theme::Theme::of(o.mode.unwrap_or_else(theme::detect));
    let (tx, rx) = mpsc::channel::<Wake>();
    let src: Box<dyn source::Source> = if o.demo {
        Box::new(source::DemoSource::new())
    } else {
        let socket = crate::daemon::conn::paths(o.socket.as_ref())?.socket;
        let daemon_tx = tx.clone();
        let wake: live::Waker = std::sync::Arc::new(move || {
            let _ = daemon_tx.send(Wake::Daemon);
        });
        Box::new(live::DaemonSource::new(
            socket,
            wake,
            o.account.clone(),
            o.server.clone(),
        ))
    };
    let mut app = view::App::new(src, theme);

    let mut terminal = ratatui::init();
    crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
    let result = (|| -> anyhow::Result<()> {
        let size = terminal.size()?;
        if intro::should_play(
            o.no_intro,
            |k| std::env::var(k).ok(),
            size.width,
            size.height,
        ) {
            play_intro(&mut terminal, &app.theme)?;
        }
        // Terminal input on its own thread, into the same channel as daemon wake-ups.
        std::thread::spawn(move || {
            while let Ok(ev) = event::read() {
                if tx.send(Wake::Input(ev)).is_err() {
                    break;
                }
            }
        });
        let mut last_tick = Instant::now();
        while !app.quit {
            terminal.draw(|f| app.draw(f))?;
            // Sleep until a key, a click, a daemon event, or the source's own timer.
            let first = match app.src.next_tick() {
                Some(every) => match rx.recv_timeout(every.saturating_sub(last_tick.elapsed())) {
                    Ok(w) => Some(w),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(w) => Some(w),
                    Err(_) => break,
                },
            };
            let mut tick = first.is_none();
            // Everything that queued up meanwhile, then one draw.
            for wake in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
            {
                match wake {
                    Wake::Input(Event::Key(k)) if k.kind != KeyEventKind::Release => app.on_key(k),
                    Wake::Input(Event::Mouse(m)) => app.on_mouse(m),
                    Wake::Input(_) => {}
                    Wake::Daemon => tick = true,
                }
                if app.quit {
                    break;
                }
                if app.start_login {
                    break;
                }
            }
            if app
                .src
                .next_tick()
                .is_some_and(|every| last_tick.elapsed() >= every)
            {
                tick = true;
            }
            if tick {
                app.src.tick();
                last_tick = Instant::now();
            }
            if app.start_login {
                break;
            }
        }
        Ok(())
    })();
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    if result.is_ok() && app.start_login {
        let bin = std::env::current_exe().unwrap_or_else(|_| CLI_BIN.into());
        let _ = std::process::Command::new(bin).arg("login").status();
        let mut o = o;
        o.no_intro = true;
        return run(o);
    }
    result
}

/// Plays the intro until it ends or any key or click skips it. Resizes rebuild the model.
fn play_intro(terminal: &mut DefaultTerminal, theme: &theme::Theme) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut model = None;
    loop {
        let t = start.elapsed().as_secs_f32();
        if t >= intro::TOTAL {
            return Ok(());
        }
        let frame_start = Instant::now();
        terminal.draw(|f| intro::draw(f, &mut model, t, theme))?;
        if event::poll(FRAME.saturating_sub(frame_start.elapsed()))? {
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => return Ok(()),
                Event::Mouse(m) if matches!(m.kind, event::MouseEventKind::Down(_)) => {
                    return Ok(());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::source::{DemoSource, Source};
    use super::spec::{CLI, Field};
    use super::theme::Theme;
    use super::view::{App, Focus, Overlay, Tab};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    pub fn key(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    pub fn ctrl(app: &mut App, c: char) {
        app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    pub fn typing(app: &mut App, text: &str) {
        for c in text.chars() {
            key(app, KeyCode::Char(c));
        }
    }

    pub fn render(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    /// Prints the screen (`-- --nocapture`), and saves it as `tui-<name>.txt` when
    /// `DASH_RENDER_DIR` is set, so the design can be reviewed without running it.
    pub fn show(name: &str, rows: &[String]) {
        let text = rows.join("\n");
        println!("--- {name}\n{text}");
        if let Ok(dir) = std::env::var("DASH_RENDER_DIR") {
            std::fs::write(format!("{dir}/tui-{name}.txt"), text + "\n").unwrap();
        }
    }

    /// `cortadis ...` as this build spells it (`cortadis-dev ...` in the dev build).
    pub fn cli(s: &str) -> String {
        s.replace("cortadis ", &format!("{CLI} "))
    }

    fn demo() -> App {
        App::new(Box::new(DemoSource::new()), Theme::DARK)
    }

    fn field(path: &str) -> Field {
        Field::by_path(path).unwrap()
    }

    #[test]
    fn main_view_shows_every_section() {
        let mut app = demo();
        let rows = render(&mut app, 120, 36);
        show("main", &rows);
        let all = rows.join("\n");
        for needle in [
            "AGENTS",
            "HARNESSES",
            "MACHINE",
            "Session",
            "Spec",
            "Decisions",
            "DEMO DATA",
            "● online",
            "reviewer",
            "✗ failed",
            "✓ signed in",
            "not installed",
            "4 decisions waiting",
            "ctrl+p",
        ] {
            assert!(all.contains(needle), "missing {needle:?}");
        }
        assert!(!all.contains('╭'), "the main view has no boxes");
        assert!(
            rows[35].contains("AGENTS"),
            "the mode shows in the status bar"
        );
    }

    #[test]
    fn edit_form_renders_every_field_in_sections() {
        let mut app = demo();
        key(&mut app, KeyCode::Enter); // edit reviewer
        let Overlay::Form(f) = &mut app.overlay else {
            panic!("form should be open")
        };
        f.draft.set(field("network"), "full");
        f.draft.list_mut(field("mounts")).push("~/data".into());
        f.draft.set(field("limits.cpus"), "lots");
        let all = render(&mut app, 120, 36).join("\n");
        for s in super::form::SECTIONS {
            assert!(all.contains(s), "missing section {s}");
        }
        assert!(all.contains("Fix 1 field to save"));
        let Overlay::Form(f) = &mut app.overlay else {
            unreachable!()
        };
        f.draft.set(field("limits.cpus"), "2");
        let rows = render(&mut app, 120, 36);
        show("form", &rows);
        assert!(rows.join("\n").contains(&cli(
            "$ cortadis agent update reviewer --network full --mount ~/data --cpus 2"
        )));
        // Every field is reachable: walk the form and collect the labels drawn.
        let mut seen = String::new();
        for _ in 0..40 {
            seen.push_str(&render(&mut app, 120, 36).join("\n"));
            key(&mut app, KeyCode::Down);
        }
        for f in Field::all() {
            assert!(seen.contains(f.label()), "missing field {}", f.label());
        }
    }

    #[test]
    fn saving_puts_the_command_on_the_note_line() {
        let mut app = demo();
        key(&mut app, KeyCode::Enter);
        let Overlay::Form(f) = &mut app.overlay else {
            panic!()
        };
        f.draft.set(field("network"), "none");
        ctrl(&mut app, 's');
        assert!(matches!(app.overlay, Overlay::None));
        let rows = render(&mut app, 120, 36);
        assert!(
            rows[34].contains(&cli("$ cortadis agent update reviewer --network none")),
            "{}",
            rows[34]
        );
        assert_eq!(
            app.src
                .snapshot()
                .agent("reviewer")
                .unwrap()
                .spec
                .network
                .as_str(),
            "none"
        );
    }

    #[test]
    fn decisions_overlay_answers_each_kind() {
        let mut app = demo();
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Down); // the question
        let rows = render(&mut app, 120, 36);
        show("decisions", &rows);
        let all = rows.join("\n");
        assert!(all.contains("Homebrew · recommended") && all.contains("Something else"));
        assert!(all.contains(&cli("$ cortadis decide dec_02 homebrew")));
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.note.as_ref().unwrap().command,
            Some(cli("cortadis decide dec_02 homebrew"))
        );
        assert_eq!(app.src.snapshot().decisions.len(), 3);
        assert!(
            matches!(app.overlay, Overlay::Decisions(_)),
            "stays open on the next decision"
        );
        key(&mut app, KeyCode::Char('n')); // deny the trust gate? no: plan has no y/n
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(
            app.note.as_ref().unwrap().command,
            Some(cli("cortadis approve dec_01"))
        );
    }

    #[test]
    fn palette_lists_actions_with_their_commands() {
        let mut app = demo();
        ctrl(&mut app, 'p');
        let rows = render(&mut app, 120, 36);
        show("palette", &rows);
        assert!(rows.join("\n").contains(&cli("$ cortadis stop reviewer")));
        typing(&mut app, "restart");
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.note.as_ref().unwrap().command,
            Some(cli("cortadis restart reviewer"))
        );
    }

    #[test]
    fn shell_split_and_actions() {
        let mut app = demo();
        key(&mut app, KeyCode::Char('x'));
        assert_eq!(app.focus, Focus::Shell);
        typing(&mut app, "curl example.com");
        key(&mut app, KeyCode::Enter);
        let rows = render(&mut app, 120, 36);
        show("shell", &rows);
        let all = rows.join("\n");
        assert!(all.contains("DEMO transcript, not a real shell"));
        assert!(all.contains("blocked by the daemon"));
        key(&mut app, KeyCode::Esc);
        assert!(app.shell.is_none());

        let _ = render(&mut app, 120, 36);
        // Click the third agent (triage): agents start on row 4.
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 6,
            row: 6,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.agent_sel, 2);
        key(&mut app, KeyCode::Char('s'));
        assert_eq!(
            app.note.as_ref().unwrap().command,
            Some(cli("cortadis run triage"))
        );
        key(&mut app, KeyCode::Char('+'));
        typing(&mut app, "ops");
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.note.as_ref().unwrap().command,
            Some(cli("cortadis agent join triage '#ops'"))
        );
        key(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tab, Tab::Spec);
        key(&mut app, KeyCode::Char('?'));
        let rows = render(&mut app, 120, 36);
        show("help", &rows);
        assert!(rows.join("\n").contains("command palette"));
    }

    #[test]
    fn delete_asks_first_and_login_never_shows_the_token() {
        let mut app = demo();
        key(&mut app, KeyCode::Char('D'));
        assert!(matches!(app.overlay, Overlay::Confirm(_)));
        let all = render(&mut app, 120, 36).join("\n");
        assert!(all.contains(&cli("$ cortadis agent rm reviewer")));
        key(&mut app, KeyCode::Char('n'));
        assert!(app.src.snapshot().agent("reviewer").is_some());

        key(&mut app, KeyCode::Tab); // harnesses
        key(&mut app, KeyCode::Down); // codex: takes a token, none stored
        key(&mut app, KeyCode::Char('l'));
        typing(&mut app, "sk-secret");
        let rows = render(&mut app, 120, 36);
        show("login", &rows);
        let all = rows.join("\n");
        assert!(!all.contains("sk-secret") && all.contains("•••••••••"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.note.as_ref().unwrap().command,
            Some(cli("cortadis harness login codex"))
        );
        assert!(app.src.snapshot().harnesses[1].token_stored);
    }

    #[test]
    fn intro_frames_are_saved_for_review() {
        for (name, t) in [("intro-1", 0.45), ("intro-2", 0.85), ("intro-3", 1.7)] {
            show(name, &super::intro::ascii(120, 36, t));
        }
    }

    #[test]
    fn light_theme_and_small_terminals_render() {
        let mut app = App::new(Box::new(DemoSource::new()), Theme::LIGHT);
        for (w, h) in [(80, 24), (40, 8), (20, 5)] {
            let _ = render(&mut app, w, h);
        }
        for c in ['n', '\0'] {
            if c == 'n' {
                key(&mut app, KeyCode::Char(c));
            } else {
                ctrl(&mut app, 'p');
            }
            let _ = render(&mut app, 80, 24);
            key(&mut app, KeyCode::Esc);
        }
        let mut src = DemoSource::new();
        for _ in 0..40 {
            src.tick();
        }
        assert!(src.snapshot().logs.len() > 8, "the demo makes up activity");
    }
}
