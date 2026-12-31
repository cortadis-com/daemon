//! The dashboard screen. A sidebar lists agents, harnesses and the machine; the main
//! area is the selected agent: its header, then tabs for the live session, its spec and
//! its decisions. A slim status bar carries the mode and key hints. Overlays: the
//! command palette (ctrl+p), decisions, the create/edit form, room prompts and help.
//!
//! It only reads `Snapshot` and sends `Action`s; where the data comes from is the
//! `Source`'s job.

use super::decide::{self, Decide};
use super::form::{self, Form};
use super::palette::{self, Cmd, Item, Palette};
use super::source::{Action, Agent, Elsewhere, Link, LogKind, Source, Status};
use super::spec::{self, CLI, Field};
use super::theme::Theme;
use super::widgets::{centered, fit, heading, hint_spans, hints, modal, status_style, status_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

/// Where the keyboard is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Agents,
    Harnesses,
    Main,
    Shell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Session,
    Spec,
    Decisions,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Session, Tab::Spec, Tab::Decisions];

    fn label(self) -> &'static str {
        match self {
            Tab::Session => "Session",
            Tab::Spec => "Spec",
            Tab::Decisions => "Decisions",
        }
    }
}

pub enum Overlay {
    None,
    Help,
    Form(Box<Form>),
    Prompt(Prompt),
    Palette(Palette),
    Decisions(Decide),
    /// A harness's sign-in token, typed without echo.
    Token(TokenPrompt),
    /// Asks before a change that can't be undone.
    Confirm(Confirm),
}

/// `harness login`: the token as typed, shown only as dots.
pub struct TokenPrompt {
    pub harness: String,
    pub name: String,
    pub token_env: String,
    pub input: String,
}

pub struct Confirm {
    pub text: String,
    pub action: Action,
}

/// A one-line question: which room to join or leave.
pub struct Prompt {
    pub agent: String,
    pub join: bool,
    pub input: String,
    /// For leave: the agent's rooms to pick from.
    pub options: Vec<String>,
    pub pick: usize,
    pub error: Option<String>,
}

/// The sandbox shell pane, opened with `x` on an agent: a real terminal from the
/// daemon (`agent.exec` with a PTY), or the demo's line-by-line transcript.
pub struct Shell {
    pub agent: String,
    pub pty: bool,
    pub lines: Vec<String>,
    pub input: String,
    /// The terminal size last sent to the daemon.
    pub size: (u16, u16),
}

/// The line above the status bar: the last change's equivalent command, or a note.
pub struct Note {
    pub text: String,
    pub command: Option<String>,
    pub error: bool,
}

pub struct App {
    pub src: Box<dyn Source>,
    pub theme: Theme,
    pub focus: Focus,
    pub tab: Tab,
    pub agent_sel: usize,
    pub harness_sel: usize,
    /// The highlighted decision in the Decisions tab.
    pub decision_sel: usize,
    /// Lines scrolled up from the bottom of the session; 0 follows it.
    pub log_scroll: usize,
    pub overlay: Overlay,
    pub shell: Option<Shell>,
    pub note: Option<Note>,
    pub quit: bool,
    /// Leave the dashboard and run `cortadis login`.
    pub start_login: bool,
    areas: Areas,
}

/// Where things were drawn, for mouse clicks.
#[derive(Default)]
struct Areas {
    agents: Vec<(usize, Rect)>,
    new_agent: Rect,
    harnesses: Vec<(usize, Rect)>,
    tabs: Vec<(Tab, Rect)>,
    main: Rect,
    session: Rect,
    shell: Rect,
    decisions: Vec<(usize, Rect)>,
    badge: Rect,
    palette_hint: Rect,
}

const SIDEBAR: u16 = 38;

impl App {
    pub fn new(src: Box<dyn Source>, theme: Theme) -> Self {
        Self {
            src,
            theme,
            focus: Focus::Agents,
            tab: Tab::Session,
            agent_sel: 0,
            harness_sel: 0,
            decision_sel: 0,
            log_scroll: 0,
            overlay: Overlay::None,
            shell: None,
            note: None,
            quit: false,
            start_login: false,
            areas: Areas::default(),
        }
    }

    fn agent(&self) -> Option<&Agent> {
        self.src.snapshot().agents.get(self.agent_sel)
    }

    fn agent_name(&self) -> Option<String> {
        self.agent().map(|a| a.spec.name.clone())
    }

    /// The selected agent when it is one of your Cortadis agents not on this machine:
    /// the sidebar lists those after this machine's.
    fn other(&self) -> Option<&Elsewhere> {
        let s = self.src.snapshot();
        self.agent_sel
            .checked_sub(s.agents.len())
            .and_then(|i| s.others.get(i))
    }

    /// How many rows the agent list has: this machine's agents, then the others.
    fn agent_rows(&self) -> usize {
        let s = self.src.snapshot();
        s.agents.len() + s.others.len()
    }

    /// Sends a change and puts its command (or why it failed) on the note line.
    fn act(&mut self, action: Action, command: Option<String>) {
        let command = command.unwrap_or_else(|| action.command());
        match self.src.act(&action) {
            Ok(()) => {
                self.note = Some(Note {
                    text: "Done".into(),
                    command: Some(command),
                    error: false,
                })
            }
            Err(why) => {
                self.note = Some(Note {
                    text: why,
                    command: None,
                    error: true,
                })
            }
        }
        self.clamp();
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.note = Some(Note {
            text: text.into(),
            command: None,
            error,
        });
    }

    fn clamp(&mut self) {
        let s = self.src.snapshot();
        self.agent_sel = self
            .agent_sel
            .min((s.agents.len() + s.others.len()).saturating_sub(1));
        self.harness_sel = self.harness_sel.min(s.harnesses.len().saturating_sub(1));
        let mine = self.agent().map_or(0, |a| s.decisions_for(&a.spec.name));
        self.decision_sel = self.decision_sel.min(mine.saturating_sub(1));
    }

    fn cycle_focus(&mut self, forward: bool) {
        let mut order = vec![Focus::Agents, Focus::Harnesses, Focus::Main];
        if self.shell.is_some() {
            order.push(Focus::Shell);
        }
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let n = order.len();
        self.focus = order[if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        }];
    }

    fn select_agent(&mut self, i: usize) {
        if i != self.agent_sel {
            self.agent_sel = i;
            self.log_scroll = 0;
            self.decision_sel = 0;
        }
    }

    // -----------------------------------------------------------------------------
    // Commands, shared by keys, clicks and the palette
    // -----------------------------------------------------------------------------

    /// Every command, for the palette: the selected agent's first, then the rest.
    pub fn commands(&self) -> Vec<Item> {
        let snap = self.src.snapshot();
        let mut items = Vec::new();
        let item = |label: String, key: &'static str, cli: Option<String>, cmd: Cmd| Item {
            label,
            key,
            cli,
            cmd,
        };
        if let Some(a) = self.agent() {
            let n = a.spec.name.clone();
            let q = spec::quote(&n);
            if startable(a.status) {
                items.push(item(
                    format!("Start {n}"),
                    "s",
                    Some(format!("{CLI} run {q}")),
                    Cmd::Act(Box::new(Action::Run(n.clone()))),
                ));
            }
            if a.status != Status::Stopped {
                items.push(item(
                    format!("Stop {n}"),
                    "s",
                    Some(format!("{CLI} stop {q}")),
                    Cmd::Act(Box::new(Action::Stop(n.clone()))),
                ));
            }
            items.push(item(
                format!("Restart {n}"),
                "r",
                Some(format!("{CLI} restart {q}")),
                Cmd::Act(Box::new(Action::Restart(n.clone()))),
            ));
            if a.status.is_live() {
                items.push(item(
                    format!("Cancel {n}'s current turn"),
                    "c",
                    Some(format!("{CLI} cancel {q}")),
                    Cmd::Act(Box::new(Action::Cancel(n.clone()))),
                ));
            }
            items.push(item(
                format!("Edit {n}"),
                "e",
                Some(format!("{CLI} agent update {q} ...")),
                Cmd::Edit,
            ));
            items.push(item(
                format!("Attach to {n}'s session"),
                "a",
                Some(format!("{CLI} attach {q} --read-only")),
                Cmd::Attach,
            ));
            items.push(item(
                format!("Open a shell in {n}'s sandbox"),
                "x",
                Some(format!("{CLI} exec -it {q}")),
                Cmd::Shell,
            ));
            items.push(item(
                format!("Add {n} to a room"),
                "+",
                Some(format!("{CLI} agent join {q} '#room'")),
                Cmd::Join,
            ));
            if !a.spec.rooms.is_empty() {
                items.push(item(
                    format!("Remove {n} from a room"),
                    "-",
                    Some(format!("{CLI} agent leave {q} '#room'")),
                    Cmd::Leave,
                ));
            }
            items.push(item(
                format!("Delete {n}"),
                "D",
                Some(format!("{CLI} agent rm {q}")),
                Cmd::Remove,
            ));
            items.push(item(
                format!("Trust git settings for {n}"),
                "",
                Some(format!("{CLI} agent trust-git {q}")),
                Cmd::TrustGit(n.clone()),
            ));
        }
        if let Some(o) = self.other() {
            let n = o.name.clone();
            items.push(item(
                format!("Run {n} here"),
                "enter",
                Some(Action::RunHere(n.clone()).command()),
                Cmd::RunHere(n),
            ));
        }
        items.push(item(
            "New agent".into(),
            "n",
            Some(format!("{CLI} agent create <name> ...")),
            Cmd::New,
        ));
        items.push(item(
            format!("Decisions ({} waiting)", snap.decisions.len()),
            "d",
            Some(format!("{CLI} decisions")),
            Cmd::Decisions,
        ));
        for (i, a) in snap.agents.iter().enumerate() {
            items.push(item(
                format!("Go to {}", a.spec.name),
                "",
                Some(format!("{CLI} inspect {}", spec::quote(&a.spec.name))),
                Cmd::Agent(i),
            ));
        }
        for (i, o) in snap.others.iter().enumerate() {
            items.push(item(
                format!("Go to {} ({})", o.name, o.place()),
                "",
                None,
                Cmd::Agent(snap.agents.len() + i),
            ));
        }
        for h in &snap.harnesses {
            if h.version.is_none() {
                continue;
            }
            let (verb, action) = if h.enabled {
                ("Turn off", Action::DisableHarness(h.id.clone()))
            } else {
                ("Turn on", Action::EnableHarness(h.id.clone()))
            };
            let cli = action.command();
            items.push(item(
                format!("{verb} {}", h.name),
                "",
                Some(cli),
                Cmd::Act(Box::new(action)),
            ));
            if h.token_env.is_some() {
                let verb = if h.token_stored {
                    "Replace the sign-in token for"
                } else {
                    "Sign in"
                };
                items.push(item(
                    format!("{verb} {}", h.name),
                    "",
                    Some(format!("{CLI} harness login {}", h.id)),
                    Cmd::Login(h.id.clone()),
                ));
            }
        }
        items.push(item("Switch light / dark".into(), "t", None, Cmd::Theme));
        items.push(item("Keys and help".into(), "?", None, Cmd::Help));
        items.push(item("Quit".into(), "q", None, Cmd::Quit));
        items
    }

    fn run(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Act(action) => self.act(*action, None),
            Cmd::Edit => self.open_edit(),
            Cmd::New => self.overlay = Overlay::Form(Box::new(Form::create(self.src.snapshot()))),
            Cmd::Join => self.open_join(),
            Cmd::Leave => self.open_leave(),
            Cmd::Attach => self.attach(),
            Cmd::Shell => self.open_shell(),
            Cmd::Decisions => self.open_decisions(None, 0),
            Cmd::Theme => self.theme = self.theme.toggled(),
            Cmd::Help => self.overlay = Overlay::Help,
            Cmd::Quit => self.quit = true,
            Cmd::Agent(i) => {
                self.select_agent(i);
                self.focus = Focus::Agents;
            }
            Cmd::Remove => self.confirm_remove(),
            Cmd::Login(h) => self.open_login(&h),
            Cmd::RunHere(n) => self.confirm_run_here(&n),
            Cmd::TrustGit(n) => self.confirm_trust_git(&n),
        }
    }

    /// Ask before running another machine's agent here: it moves, like `agent move`.
    fn confirm_run_here(&mut self, name: &str) {
        let Some(o) = self.src.snapshot().others.iter().find(|o| o.name == name) else {
            return;
        };
        let text = match &o.machine {
            Some(m) => format!(
                "Run {} here? It moves from {m} to this machine; {m} stops running it.",
                o.handle
            ),
            None => format!(
                "Run {} on this machine? It runs on no machine now.",
                o.handle
            ),
        };
        self.overlay = Overlay::Confirm(Confirm {
            text,
            action: Action::RunHere(name.to_owned()),
        });
    }

    fn open_edit(&mut self) {
        if let Some(spec) = self.agent().map(|a| a.spec.clone()) {
            self.overlay = Overlay::Form(Box::new(Form::edit(self.src.snapshot(), &spec)));
        }
    }

    fn open_join(&mut self) {
        if let Some(agent) = self.agent_name() {
            self.overlay = Overlay::Prompt(Prompt {
                agent,
                join: true,
                input: "#".into(),
                options: vec![],
                pick: 0,
                error: None,
            });
        }
    }

    fn open_leave(&mut self) {
        let Some(a) = self.agent() else { return };
        let (agent, rooms) = (a.spec.name.clone(), a.spec.rooms.clone());
        if rooms.is_empty() {
            self.say(format!("{agent} isn't in any room."), true);
        } else {
            self.overlay = Overlay::Prompt(Prompt {
                agent,
                join: false,
                input: String::new(),
                options: rooms,
                pick: 0,
                error: None,
            });
        }
    }

    fn open_decisions(&mut self, agent: Option<String>, start: usize) {
        let all = &self.src.snapshot().decisions;
        let d = Decide::new(agent, all, start);
        if d.shown(all).is_empty() {
            self.say("Nothing waiting on you.", false);
        } else {
            self.overlay = Overlay::Decisions(d);
        }
    }

    fn attach(&mut self) {
        let Some(name) = self.agent_name() else {
            return;
        };
        self.note = Some(Note {
            text: format!("Watching {name}'s live session, read-only"),
            command: Some(format!("{CLI} attach {} --read-only", spec::quote(&name))),
            error: false,
        });
        self.tab = Tab::Session;
        self.log_scroll = 0;
        self.focus = Focus::Main;
    }

    fn open_shell(&mut self) {
        let Some(name) = self.agent_name() else {
            return;
        };
        self.close_shell();
        // The pane's size: half the session area under the header and tabs.
        let main = self.areas.main;
        let size = (
            ((main.height.saturating_sub(7)) / 2)
                .saturating_sub(3)
                .max(4),
            main.width.max(20),
        );
        match self.src.pty_open(&name, size.0, size.1) {
            Ok(true) => {
                self.shell = Some(Shell {
                    agent: name.clone(),
                    pty: true,
                    lines: vec![],
                    input: String::new(),
                    size,
                });
                self.note = Some(Note {
                    text: format!("Shell in {name}'s sandbox · esc closes it"),
                    command: Some(format!("{CLI} exec -it {}", spec::quote(&name))),
                    error: false,
                });
            }
            Ok(false) => {
                let dir = self
                    .agent()
                    .map(|a| spec::tilde(&a.spec.dir))
                    .unwrap_or_default();
                let mut lines = vec![
                    format!(
                        "Sandbox of {name}: writes only in {dir} and its mounts; secrets hidden."
                    ),
                    "exit or esc closes it.".to_owned(),
                    String::new(),
                ];
                for cmd in ["pwd", "cat ~/.ssh/id_ed25519"] {
                    lines.push(format!("{name}$ {cmd}"));
                    lines.extend(self.src.shell(&name, cmd));
                }
                self.shell = Some(Shell {
                    agent: name.clone(),
                    pty: false,
                    lines,
                    input: String::new(),
                    size,
                });
                self.note = Some(Note {
                    text: format!("Shell in {name}'s sandbox (demo transcript)"),
                    command: Some(format!("{CLI} exec -it {}", spec::quote(&name))),
                    error: false,
                });
            }
            Err(why) => return self.say(why, true),
        }
        self.tab = Tab::Session;
        self.focus = Focus::Shell;
    }

    fn close_shell(&mut self) {
        if self.shell.take().is_some_and(|s| s.pty) {
            self.src.pty_close();
        }
    }

    fn confirm_remove(&mut self) {
        if let Some(name) = self.agent_name() {
            let text = format!("Delete {name}? It stops if running; its spec and logs go.");
            self.overlay = Overlay::Confirm(Confirm {
                text,
                action: Action::Remove(name),
            });
        }
    }

    fn confirm_trust_git(&mut self, name: &str) {
        match self.src.git_diff(name) {
            Ok(diff) => {
                let mut text = if diff.changes.is_empty() {
                    format!("No git settings changed for {name}. Refresh the baseline?")
                } else {
                    format!("Accept these git settings for {name}?")
                };
                for c in &diff.changes {
                    text.push('\n');
                    match c.kind.as_str() {
                        "key" => {
                            let key = c.key.as_deref().unwrap_or("?");
                            let old = c.old.as_deref().unwrap_or("(unset)");
                            let new = c.new.as_deref().unwrap_or("(unset)");
                            text.push_str(&format!("{key}: {old} -> {new}"));
                        }
                        "hook" => {
                            let what = match (&c.old, &c.new) {
                                (None, Some(_)) => "added",
                                (Some(_), None) => "removed",
                                _ => "changed",
                            };
                            text.push_str(&format!("hook {what}: {}", c.path));
                            if let Some(d) = &c.diff {
                                for line in d.lines().take(8) {
                                    text.push('\n');
                                    text.push_str(line);
                                }
                            }
                        }
                        _ => text.push_str(&format!("{}: {:?} -> {:?}", c.path, c.old, c.new)),
                    }
                }
                self.overlay = Overlay::Confirm(Confirm {
                    text,
                    action: Action::TrustGit(name.to_owned()),
                });
            }
            Err(why) => self.say(why, true),
        }
    }

    fn open_login(&mut self, id: &str) {
        let Some(h) = self.src.snapshot().harnesses.iter().find(|h| h.id == id) else {
            return;
        };
        match &h.token_env {
            None => {
                let msg = format!(
                    "{} takes no token from the daemon; sign in with `{}` itself.",
                    h.name, h.command
                );
                self.say(msg, true);
            }
            Some(var) => {
                self.overlay = Overlay::Token(TokenPrompt {
                    harness: h.id.clone(),
                    name: h.name.clone(),
                    token_env: var.clone(),
                    input: String::new(),
                });
            }
        }
    }

    fn toggle_harness(&mut self) {
        if let Some(h) = self.src.snapshot().harnesses.get(self.harness_sel) {
            let action = if h.enabled {
                Action::DisableHarness(h.id.clone())
            } else {
                Action::EnableHarness(h.id.clone())
            };
            self.act(action, None);
        }
    }

    fn start_stop(&mut self) {
        let Some(a) = self.agent() else { return };
        let name = a.spec.name.clone();
        let action = if startable(a.status) {
            Action::Run(name)
        } else {
            Action::Stop(name)
        };
        self.act(action, None);
    }

    // -----------------------------------------------------------------------------
    // Keys
    // -----------------------------------------------------------------------------

    pub fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // A real shell gets ctrl+c (to interrupt what runs in it), like any terminal.
        let in_pty = self.focus == Focus::Shell
            && matches!(self.overlay, Overlay::None)
            && self.shell.as_ref().is_some_and(|s| s.pty);
        if ctrl && key.code == KeyCode::Char('c') && !in_pty {
            self.quit = true;
            return;
        }
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::None => {}
            Overlay::Help => return,
            Overlay::Form(f) => return self.form_outcome(f, |f| f.on_key(key)),
            Overlay::Prompt(p) => return self.prompt_key(p, key),
            Overlay::Palette(mut p) => {
                match p.on_key(key) {
                    palette::Outcome::Stay => self.overlay = Overlay::Palette(p),
                    palette::Outcome::Close => {}
                    palette::Outcome::Run(cmd) => self.run(cmd),
                }
                return;
            }
            Overlay::Decisions(mut d) => {
                let out = d.on_key(key, &self.src.snapshot().decisions);
                return self.decide_outcome(d, out);
            }
            Overlay::Token(p) => return self.token_key(p, key),
            Overlay::Confirm(c) => {
                match key.code {
                    KeyCode::Enter | KeyCode::Char('y') => match c.action {
                        // Confirmed: pick its harness and folder, then it is created here.
                        Action::RunHere(n) => {
                            self.overlay =
                                Overlay::Form(Box::new(Form::run_here(self.src.snapshot(), &n)))
                        }
                        action => self.act(action, None),
                    },
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {}
                    _ => self.overlay = Overlay::Confirm(c),
                }
                return;
            }
        }

        // The daemon isn't there: only retry, theme and quit mean anything.
        if let Link::Down { .. } = self.src.link() {
            match key.code {
                KeyCode::Char('r') => self.src.retry(),
                KeyCode::Char('q') => self.quit = true,
                KeyCode::Char('t') => self.theme = self.theme.toggled(),
                _ => {}
            }
            return;
        }

        if self.focus == Focus::Shell && self.shell_key(key) {
            return;
        }
        if ctrl && key.code == KeyCode::Char('p') {
            self.overlay = Overlay::Palette(Palette::new(self.commands()));
            return;
        }

        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.overlay = Overlay::Help,
            KeyCode::Char(':') => self.overlay = Overlay::Palette(Palette::new(self.commands())),
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Char('1') => self.tab = Tab::Session,
            KeyCode::Char('2') => self.tab = Tab::Spec,
            KeyCode::Char('3') => self.tab = Tab::Decisions,
            KeyCode::Char(']') => {
                self.tab =
                    Tab::ALL[(Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0) + 1) % 3]
            }
            KeyCode::Char('[') => {
                self.tab =
                    Tab::ALL[(Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0) + 2) % 3]
            }
            KeyCode::Char('t') => self.theme = self.theme.toggled(),
            KeyCode::Char('n') => self.run(Cmd::New),
            KeyCode::Char('d') => self.open_decisions(None, 0),
            KeyCode::Char('L') if self.src.snapshot().machine.signed_out.is_some() => {
                self.start_login = true;
            }
            KeyCode::Esc if self.shell.is_some() => {
                self.close_shell();
                self.focus = Focus::Agents;
            }
            KeyCode::Esc => self.focus = Focus::Agents,
            _ => match self.focus {
                Focus::Agents => self.agent_key(key),
                Focus::Harnesses => self.harness_key(key),
                Focus::Main => self.main_key(key),
                Focus::Shell => {}
            },
        }
    }

    fn up_down(sel: &mut usize, len: usize, code: KeyCode) -> bool {
        match code {
            KeyCode::Up | KeyCode::Char('k') => *sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *sel = (*sel + 1).min(len.saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => *sel = 0,
            KeyCode::End | KeyCode::Char('G') => *sel = len.saturating_sub(1),
            _ => return false,
        }
        true
    }

    fn agent_key(&mut self, key: KeyEvent) {
        let len = self.agent_rows();
        let mut sel = self.agent_sel;
        if Self::up_down(&mut sel, len, key.code) {
            self.select_agent(sel);
            return;
        }
        if let Some(n) = self.other().map(|o| o.name.clone()) {
            match key.code {
                KeyCode::Enter | KeyCode::Char('h') => self.confirm_run_here(&n),
                KeyCode::Right | KeyCode::Char('l') => self.focus = Focus::Main,
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char('e') => self.open_edit(),
            KeyCode::Right | KeyCode::Char('l') => self.focus = Focus::Main,
            KeyCode::Char('s') => self.start_stop(),
            KeyCode::Char('r') => {
                if let Some(n) = self.agent_name() {
                    self.act(Action::Restart(n), None);
                }
            }
            KeyCode::Char('+') => self.open_join(),
            KeyCode::Char('-') => self.open_leave(),
            KeyCode::Char('a') => self.attach(),
            KeyCode::Char('x') => self.open_shell(),
            KeyCode::Char('c') => {
                if let Some(n) = self.agent_name() {
                    self.act(Action::Cancel(n), None);
                }
            }
            KeyCode::Char('D') | KeyCode::Delete => self.confirm_remove(),
            _ => {}
        }
    }

    fn harness_key(&mut self, key: KeyEvent) {
        let len = self.src.snapshot().harnesses.len();
        if Self::up_down(&mut self.harness_sel, len, key.code) {
            return;
        }
        if matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
            self.toggle_harness();
        } else if key.code == KeyCode::Char('l')
            && let Some(id) = self
                .src
                .snapshot()
                .harnesses
                .get(self.harness_sel)
                .map(|h| h.id.clone())
        {
            self.open_login(&id);
        }
    }

    fn main_key(&mut self, key: KeyEvent) {
        match self.tab {
            Tab::Session => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.log_scroll += 1,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.log_scroll = self.log_scroll.saturating_sub(1)
                }
                KeyCode::PageUp => self.log_scroll += 10,
                KeyCode::PageDown => self.log_scroll = self.log_scroll.saturating_sub(10),
                KeyCode::End | KeyCode::Char('f') => self.log_scroll = 0,
                KeyCode::Left | KeyCode::Char('h') => self.focus = Focus::Agents,
                _ => self.agent_key(key),
            },
            Tab::Spec => match key.code {
                KeyCode::Left | KeyCode::Char('h') => self.focus = Focus::Agents,
                _ => self.agent_key(key),
            },
            Tab::Decisions => {
                let mine = self
                    .agent()
                    .map_or(0, |a| self.src.snapshot().decisions_for(&a.spec.name));
                if Self::up_down(&mut self.decision_sel, mine, key.code) {
                    return;
                }
                match key.code {
                    KeyCode::Enter => {
                        let agent = self.agent_name();
                        self.open_decisions(agent, self.decision_sel);
                    }
                    KeyCode::Left | KeyCode::Char('h') => self.focus = Focus::Agents,
                    _ => {}
                }
            }
        }
    }

    /// Keys typed into the shell pane. False lets the global keys (tab, esc) through.
    fn shell_key(&mut self, key: KeyEvent) -> bool {
        let Some(shell) = self.shell.as_mut() else {
            return false;
        };
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc) {
            return false;
        }
        if shell.pty {
            if let Some(bytes) = key_bytes(key) {
                self.src.pty_input(&bytes);
            }
            return true;
        }
        match key.code {
            KeyCode::Char(c) => shell.input.push(c),
            KeyCode::Backspace => {
                shell.input.pop();
            }
            KeyCode::Enter => {
                let line = std::mem::take(&mut shell.input);
                if line.trim() == "exit" {
                    self.close_shell();
                    self.focus = Focus::Agents;
                    return true;
                }
                let agent = shell.agent.clone();
                let out = self.src.shell(&agent, &line);
                if let Some(shell) = self.shell.as_mut() {
                    shell.lines.push(format!("{agent}$ {line}"));
                    shell.lines.extend(out);
                }
            }
            _ => {}
        }
        true
    }

    fn token_key(&mut self, mut p: TokenPrompt, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter if !p.input.trim().is_empty() => {
                let token = std::mem::take(&mut p.input);
                self.act(Action::Login(p.harness, token.trim().to_owned()), None);
                return;
            }
            KeyCode::Backspace => {
                p.input.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => p.input.push(c),
            _ => {}
        }
        self.overlay = Overlay::Token(p);
    }

    fn form_outcome(&mut self, mut f: Box<Form>, step: impl FnOnce(&mut Form) -> form::Outcome) {
        match step(&mut f) {
            form::Outcome::Stay => self.overlay = Overlay::Form(f),
            form::Outcome::Cancel => self.say("Closed without saving", false),
            form::Outcome::Unchanged => self.say("No changes to save", false),
            form::Outcome::Save(action, cmd) => {
                let created = match &*action {
                    Action::Create(s) | Action::CreateHere(s) => Some(s.name.clone()),
                    _ => None,
                };
                self.act(*action, Some(cmd));
                if let Some(name) = created {
                    let agents = &self.src.snapshot().agents;
                    let i = agents
                        .iter()
                        .position(|a| a.spec.name == name)
                        .unwrap_or(agents.len().saturating_sub(1));
                    self.select_agent(i);
                }
            }
        }
    }

    fn decide_outcome(&mut self, mut d: Decide, out: decide::Outcome) {
        match out {
            decide::Outcome::Stay => self.overlay = Overlay::Decisions(d),
            decide::Outcome::Close => {}
            decide::Outcome::Answer(action) => {
                self.act(*action, None);
                if d.after_answer(&self.src.snapshot().decisions) {
                    self.overlay = Overlay::Decisions(d);
                }
            }
        }
    }

    fn prompt_key(&mut self, mut p: Prompt, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let agent = p.agent.clone();
                if p.join {
                    let room = p.input.trim().to_owned();
                    if let Err(why) = spec::validate_room(&room) {
                        p.error = Some(why);
                        self.overlay = Overlay::Prompt(p);
                        return;
                    }
                    self.act(Action::Join(agent, room), None);
                } else if let Some(room) = p.options.get(p.pick).cloned() {
                    self.act(Action::Leave(agent, room), None);
                }
                return;
            }
            KeyCode::Up | KeyCode::Left if !p.join => p.pick = p.pick.saturating_sub(1),
            KeyCode::Down | KeyCode::Right if !p.join => {
                p.pick = (p.pick + 1).min(p.options.len().saturating_sub(1))
            }
            KeyCode::Backspace if p.join => {
                p.input.pop();
                p.error = None;
            }
            KeyCode::Char(c) if p.join => {
                p.input.push(c);
                p.error = None;
            }
            _ => {}
        }
        self.overlay = Overlay::Prompt(p);
    }

    // -----------------------------------------------------------------------------
    // Mouse
    // -----------------------------------------------------------------------------

    pub fn on_mouse(&mut self, m: MouseEvent) {
        let pos = Position::new(m.column, m.row);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => self.click(pos),
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if matches!(self.overlay, Overlay::Decisions(_)) =>
            {
                if let Overlay::Decisions(d) = &mut self.overlay {
                    d.scroll_by(if m.kind == MouseEventKind::ScrollDown {
                        3
                    } else {
                        -3
                    });
                }
            }
            MouseEventKind::ScrollUp if self.areas.session.contains(pos) => self.log_scroll += 3,
            MouseEventKind::ScrollDown if self.areas.session.contains(pos) => {
                self.log_scroll = self.log_scroll.saturating_sub(3)
            }
            _ => {}
        }
    }

    fn click(&mut self, pos: Position) {
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::None => {}
            Overlay::Help => return,
            Overlay::Form(f) => return self.form_outcome(f, |f| f.on_click(pos.x, pos.y)),
            Overlay::Prompt(p) => {
                self.overlay = Overlay::Prompt(p);
                return;
            }
            Overlay::Palette(mut p) => {
                match p.on_click(pos.x, pos.y) {
                    palette::Outcome::Run(cmd) => self.run(cmd),
                    _ => self.overlay = Overlay::Palette(p),
                }
                return;
            }
            Overlay::Decisions(mut d) => {
                let out = d.on_click(pos.x, pos.y, &self.src.snapshot().decisions);
                return self.decide_outcome(d, out);
            }
            o @ (Overlay::Token(_) | Overlay::Confirm(_)) => {
                self.overlay = o;
                return;
            }
        }
        if let Link::Down { .. } = self.src.link() {
            return;
        }
        let a = &self.areas;
        let hit =
            |list: &[(usize, Rect)]| list.iter().find(|(_, r)| r.contains(pos)).map(|(i, _)| *i);
        if a.badge.contains(pos) {
            self.open_decisions(None, 0);
        } else if a.palette_hint.contains(pos) {
            self.overlay = Overlay::Palette(Palette::new(self.commands()));
        } else if let Some(i) = hit(&a.agents) {
            self.focus = Focus::Agents;
            self.select_agent(i);
        } else if a.new_agent.contains(pos) {
            self.run(Cmd::New);
        } else if let Some(i) = hit(&a.harnesses) {
            let again = self.focus == Focus::Harnesses && self.harness_sel == i;
            self.focus = Focus::Harnesses;
            self.harness_sel = i;
            // A second click on the same harness toggles it.
            if again {
                self.toggle_harness();
            }
        } else if let Some((tab, _)) = a.tabs.iter().find(|(_, r)| r.contains(pos)) {
            self.tab = *tab;
            self.focus = Focus::Main;
        } else if let Some(i) = hit(&a.decisions) {
            self.focus = Focus::Main;
            if self.decision_sel == i {
                let agent = self.agent_name();
                self.open_decisions(agent, i);
            }
            self.decision_sel = i;
        } else if a.shell.contains(pos) {
            self.focus = Focus::Shell;
        } else if a.main.contains(pos) {
            self.focus = Focus::Main;
        }
    }

    // -----------------------------------------------------------------------------
    // Drawing
    // -----------------------------------------------------------------------------

    pub fn draw(&mut self, frame: &mut Frame) {
        let t = self.theme;
        let area = frame.area();
        frame.render_widget(Block::new().style(Style::new().bg(t.bg).fg(t.text)), area);
        if area.height < 8 || area.width < 40 {
            frame.render_widget(Paragraph::new("Make the terminal a little bigger."), area);
            return;
        }
        if let Link::Down { reason, retry_in } = self.src.link() {
            return draw_down(frame, &t, area, &reason, retry_in);
        }
        let header = Rect::new(area.x, area.y, area.width, 1);
        let snap = self.src.snapshot();
        if let Some(text) = &snap.machine.signed_out {
            frame.render_widget(
                Line::from(vec![
                    Span::styled(
                        format!(" {text} "),
                        Style::new().fg(t.bg).bg(t.err).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("  L login", Style::new().fg(t.err)),
                ]),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        } else {
            frame.render_widget(
                Line::from(Span::styled(
                    format!(" {}", account_line(&snap.machine)),
                    Style::new().fg(t.muted),
                )),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        }
        let body = Rect::new(
            area.x,
            area.y + 2,
            area.width,
            area.height.saturating_sub(4),
        );
        let note = Rect::new(area.x, area.y + area.height - 2, area.width, 1);
        let bar = Rect::new(area.x, area.y + area.height - 1, area.width, 1);

        self.draw_header(frame, header);
        let side_w = SIDEBAR.min(area.width / 3);
        let side = Rect::new(body.x + 1, body.y, side_w - 1, body.height);
        let rule_x = body.x + side_w;
        for y in body.y..body.y + body.height {
            frame.render_widget(
                Span::styled("│", Style::new().fg(t.line)),
                Rect::new(rule_x, y, 1, 1),
            );
        }
        let main = Rect::new(
            rule_x + 3,
            body.y,
            area.width.saturating_sub(side_w + 5),
            body.height,
        );
        self.draw_sidebar(frame, side);
        self.areas.main = main;
        if self.focus == Focus::Harnesses {
            self.draw_harness(frame, main);
        } else {
            self.draw_agent(frame, main);
        }
        self.draw_note(frame, note);
        self.draw_bar(frame, bar);

        match &mut self.overlay {
            Overlay::None => {}
            Overlay::Help => draw_help(frame, &t, area),
            Overlay::Form(f) => f.draw(frame, &t, area),
            Overlay::Prompt(p) => draw_prompt(frame, &t, area, p),
            Overlay::Palette(p) => p.draw(frame, &t, area),
            Overlay::Decisions(d) => d.draw(frame, &t, area, &self.src.snapshot().decisions),
            Overlay::Token(p) => draw_token(frame, &t, area, p),
            Overlay::Confirm(c) => draw_confirm(frame, &t, area, c),
        }
    }

    fn draw_header(&mut self, frame: &mut Frame, area: Rect) {
        let t = self.theme;
        let s = self.src.snapshot();
        let (dot, word, color) = if s.machine.online {
            ("●", "online", t.ok)
        } else {
            ("○", "offline", t.err)
        };
        frame.render_widget(
            Line::from(vec![
                Span::styled(
                    " ◆ cortadis",
                    Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("   {}", s.machine.name), Style::new().fg(t.text)),
                Span::styled(
                    format!("  daemon {}  ", s.machine.daemon_version),
                    Style::new().fg(t.faint),
                ),
                Span::styled(format!("{dot} {word}"), Style::new().fg(color)),
            ]),
            area,
        );
        // Right side, built from the right edge so each part's click area is known.
        let waiting = s.decisions.len();
        let mut parts: Vec<(Span, bool, bool)> = Vec::new();
        if self.src.is_demo() {
            parts.push((
                Span::styled(
                    " DEMO DATA ",
                    Style::new()
                        .fg(t.bg)
                        .bg(t.warn)
                        .add_modifier(Modifier::BOLD),
                ),
                false,
                false,
            ));
        }
        if waiting > 0 {
            let text = format!(
                " ⚑ {waiting} decision{} waiting ",
                if waiting == 1 { "" } else { "s" }
            );
            parts.push((
                Span::styled(text, Style::new().fg(t.warn).add_modifier(Modifier::BOLD)),
                true,
                false,
            ));
        }
        parts.push((
            Span::styled(" ctrl+p commands ", Style::new().fg(t.faint)),
            false,
            true,
        ));
        let mut x = area.x + area.width;
        let mut spans = Vec::new();
        for (span, badge, palette) in parts.into_iter().rev() {
            let w = span.width() as u16;
            x = x.saturating_sub(w + 1);
            let r = Rect::new(x, area.y, w, 1);
            if badge {
                self.areas.badge = r;
            }
            if palette {
                self.areas.palette_hint = r;
            }
            spans.insert(0, Span::raw(" "));
            spans.insert(0, span);
        }
        frame.render_widget(Line::from(spans).right_aligned(), area);
    }

    fn draw_sidebar(&mut self, frame: &mut Frame, area: Rect) {
        let t = self.theme;
        let snap = self.src.snapshot();
        let w = area.width as usize;
        let mut lines = Vec::new();
        self.areas.agents.clear();
        self.areas.harnesses.clear();
        let row_y = |lines: &Vec<Line>| area.y + lines.len() as u16;

        let pad = |l: Line<'static>| {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(l.spans);
            Line::from(spans)
        };
        lines.push(pad(heading(
            &t,
            "Agents",
            Some((snap.agents.len() + snap.others.len()).to_string()),
            w.saturating_sub(3),
        )));
        lines.push(Line::default());
        for (i, a) in snap.agents.iter().enumerate() {
            let sel = i == self.agent_sel;
            let active = sel && matches!(self.focus, Focus::Agents | Focus::Main | Focus::Shell);
            let base = if active {
                Style::new().bg(t.accent_soft)
            } else if sel {
                Style::new().bg(t.selected)
            } else {
                Style::new()
            };
            let waiting = snap.decisions_for(&a.spec.name);
            let badge = if waiting > 0 {
                format!("⚑ {waiting}")
            } else {
                String::new()
            };
            self.areas
                .agents
                .push((i, Rect::new(area.x, row_y(&lines), area.width, 1)));
            lines.push(Line::from(vec![
                Span::styled(if sel { "▌ " } else { "  " }, base.fg(t.accent)),
                Span::styled(
                    fit(&a.spec.name, w.saturating_sub(21)),
                    base.fg(t.text).add_modifier(if sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
                Span::styled(fit(&badge, 5), base.fg(t.warn)),
                Span::styled(
                    fit(status_text(a.status), 11),
                    base.patch(status_style(&t, a.status)),
                ),
                Span::styled(" ", base),
            ]));
        }
        // Your other Cortadis agents, dimmed: on another machine, or on none.
        for (j, o) in snap.others.iter().enumerate() {
            let i = snap.agents.len() + j;
            let sel = i == self.agent_sel;
            let active = sel && matches!(self.focus, Focus::Agents | Focus::Main | Focus::Shell);
            let base = if active {
                Style::new().bg(t.accent_soft)
            } else if sel {
                Style::new().bg(t.selected)
            } else {
                Style::new()
            };
            self.areas
                .agents
                .push((i, Rect::new(area.x, row_y(&lines), area.width, 1)));
            lines.push(Line::from(vec![
                Span::styled(if sel { "▌ " } else { "  " }, base.fg(t.accent)),
                Span::styled(fit(&o.name, w.saturating_sub(16)), base.fg(t.faint)),
                Span::styled(fit(&o.place(), 13), base.fg(t.faint)),
                Span::styled(" ", base),
            ]));
        }
        self.areas.new_agent = Rect::new(area.x, row_y(&lines), area.width, 1);
        lines.push(Line::from(vec![
            Span::styled("  + New agent", Style::new().fg(t.faint)),
            Span::styled(
                format!("{:>w$}", "n ", w = w.saturating_sub(13)),
                Style::new().fg(t.faint),
            ),
        ]));
        lines.push(Line::default());
        lines.push(Line::default());

        let on = snap
            .harnesses
            .iter()
            .filter(|h| h.enabled && h.version.is_some())
            .count();
        lines.push(pad(heading(
            &t,
            "Harnesses",
            Some(format!("{on} on")),
            w.saturating_sub(3),
        )));
        lines.push(Line::default());
        for (i, h) in snap.harnesses.iter().enumerate() {
            let sel = self.focus == Focus::Harnesses && i == self.harness_sel;
            let base = if sel {
                Style::new().bg(t.accent_soft)
            } else {
                Style::new()
            };
            let (glyph, state, state_style) = match (h.version.is_some(), h.enabled) {
                (false, _) => ("–", "n/a", t.faint),
                (true, true) => ("■", "on", t.ok),
                (true, false) => ("□", "off", t.muted),
            };
            let (sign, sign_style) = sign_in(&t, h);
            self.areas
                .harnesses
                .push((i, Rect::new(area.x, row_y(&lines), area.width, 1)));
            lines.push(Line::from(vec![
                Span::styled(if sel { "▌ " } else { "  " }, base.fg(t.accent)),
                Span::styled(format!("{glyph} "), base.fg(state_style)),
                Span::styled(
                    fit(&h.name, w.saturating_sub(22)),
                    base.fg(if h.version.is_some() { t.text } else { t.faint }),
                ),
                Span::styled(fit(state, 4), base.fg(state_style)),
                Span::styled(fit(sign, 13), base.fg(sign_style)),
                Span::styled(" ", base),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::default());

        let m = &snap.machine;
        lines.push(pad(heading(&t, "Machine", None, w.saturating_sub(3))));
        lines.push(Line::default());
        let kv = |k: &str, v: String| {
            Line::from(vec![
                Span::styled(format!("  {}", fit(k, 9)), Style::new().fg(t.faint)),
                Span::styled(fit(&v, w.saturating_sub(11)), Style::new().fg(t.muted)),
            ])
        };
        lines.push(kv("system", m.os.clone()));
        lines.push(kv(
            "running",
            format!("{} of {} slots", snap.running(), m.max_running),
        ));
        lines.push(kv("account", m.signed_in_as.clone()));
        lines.push(kv("server", m.server.clone()));
        lines.push(kv(
            "tokens",
            if m.keychain == "os" {
                "in the OS keychain".into()
            } else {
                format!("{} keychain", m.keychain)
            },
        ));
        frame.render_widget(Paragraph::new(lines), area);
    }

    /// The main area when an agent is selected: header, tabs, and the tab's content.
    fn draw_agent(&mut self, frame: &mut Frame, area: Rect) {
        let t = self.theme;
        self.areas.tabs.clear();
        self.areas.decisions.clear();
        self.areas.session = Rect::default();
        self.areas.shell = Rect::default();
        let Some(a) = self.agent().cloned() else {
            if let Some(o) = self.other().cloned() {
                return self.draw_other(frame, area, &o);
            }
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "No agents yet. Press n to create one.",
                    Style::new().fg(t.faint),
                )),
                area,
            );
            return;
        };
        let snap = self.src.snapshot();
        let w = area.width as usize;

        // Header: name and status, then what it is, then how it's sandboxed.
        let status = format!("{} · {}", status_text(a.status), a.since);
        let row0 = Rect::new(area.x, area.y, area.width, 1);
        frame.render_widget(
            Span::styled(
                a.spec.name.clone(),
                Style::new().fg(t.text).add_modifier(Modifier::BOLD),
            ),
            row0,
        );
        frame.render_widget(
            Line::from(Span::styled(status, status_style(&t, a.status))).right_aligned(),
            row0,
        );
        let rooms = if a.spec.rooms.is_empty() {
            "no rooms".to_owned()
        } else {
            a.spec.rooms.join(" ")
        };
        frame.render_widget(
            Line::from(vec![
                Span::styled(a.spec.harness.clone(), Style::new().fg(t.muted)),
                Span::styled("  ·  ", Style::new().fg(t.line_focus)),
                Span::styled(spec::tilde(&a.spec.dir), Style::new().fg(t.muted)),
                Span::styled("  ·  ", Style::new().fg(t.line_focus)),
                Span::styled(rooms, Style::new().fg(t.accent)),
            ]),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
        let backend = match (&a.sandbox, a.spec.isolation) {
            (Some(b), _) => format!(" ({b})"),
            (None, spec::Isolation::Vm) => format!(" ({})", a.spec.vm_backend.as_str()),
            _ => String::new(),
        };
        let sandbox = if a.spec.isolation == spec::Isolation::None {
            Span::styled(
                format!("! no sandbox · network {}", a.spec.network.as_str()),
                Style::new().fg(t.warn),
            )
        } else {
            Span::styled(
                format!(
                    "{} sandbox{backend} · network {}",
                    a.spec.isolation.as_str(),
                    a.spec.network.as_str()
                ),
                Style::new().fg(t.faint),
            )
        };
        frame.render_widget(
            Line::from(vec![
                sandbox,
                Span::styled(
                    format!(
                        " · worktree {} · restart {}",
                        a.spec.worktree.as_str(),
                        a.spec.restart.as_str()
                    ),
                    Style::new().fg(t.faint),
                ),
            ]),
            Rect::new(area.x, area.y + 2, area.width, 1),
        );

        // Tabs, with an accent rule under the active one.
        let tabs_y = area.y + 4;
        let mut x = area.x;
        let mut spans = Vec::new();
        let mut rule = Vec::new();
        let main_focused = matches!(self.focus, Focus::Main | Focus::Shell);
        for (i, tab) in Tab::ALL.iter().enumerate() {
            let count = if *tab == Tab::Decisions {
                snap.decisions_for(&a.spec.name)
            } else {
                0
            };
            let label = if count > 0 {
                format!("{} {}  {count}", i + 1, tab.label())
            } else {
                format!("{} {}", i + 1, tab.label())
            };
            let on = *tab == self.tab;
            let style = if on {
                Style::new()
                    .fg(if main_focused { t.accent } else { t.text })
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(t.faint)
            };
            let tw = label.chars().count() as u16;
            self.areas.tabs.push((*tab, Rect::new(x, tabs_y, tw, 1)));
            spans.push(Span::styled(label, style));
            spans.push(Span::raw("    "));
            rule.push(Span::styled(
                if on { "━" } else { "─" }.repeat(tw as usize),
                Style::new().fg(if on { t.accent } else { t.line }),
            ));
            rule.push(Span::styled("─".repeat(4), Style::new().fg(t.line)));
            x += tw + 4;
        }
        let used: usize = rule.iter().map(|s| s.width()).sum();
        rule.push(Span::styled(
            "─".repeat(w.saturating_sub(used)),
            Style::new().fg(t.line),
        ));
        frame.render_widget(Line::from(spans), Rect::new(area.x, tabs_y, area.width, 1));
        frame.render_widget(
            Line::from(rule),
            Rect::new(area.x, tabs_y + 1, area.width, 1),
        );

        let content = Rect::new(
            area.x,
            tabs_y + 3,
            area.width,
            area.height.saturating_sub(7),
        );
        match self.tab {
            Tab::Session => self.draw_session(frame, content, &a),
            Tab::Spec => self.draw_spec(frame, content, &a),
            Tab::Decisions => self.draw_agent_decisions(frame, content, &a),
        }
    }

    /// One of your Cortadis agents that runs elsewhere: where, and how to run it here.
    fn draw_other(&mut self, frame: &mut Frame, area: Rect, o: &Elsewhere) {
        let t = self.theme;
        let row0 = Rect::new(area.x, area.y, area.width, 1);
        frame.render_widget(
            Span::styled(
                o.name.clone(),
                Style::new().fg(t.muted).add_modifier(Modifier::BOLD),
            ),
            row0,
        );
        let state = match (&o.machine, o.online) {
            (Some(_), true) => "online",
            (Some(_), false) => "offline",
            (None, _) => "no machine",
        };
        frame.render_widget(
            Line::from(Span::styled(state, Style::new().fg(t.faint))).right_aligned(),
            row0,
        );
        let where_ = match &o.machine {
            Some(m) => format!("Runs on {m}, not on this machine."),
            None => "A Cortadis agent that runs on no machine.".to_owned(),
        };
        let lines = vec![
            Line::from(Span::styled(o.handle.clone(), Style::new().fg(t.accent))),
            Line::default(),
            Line::from(Span::styled(where_, Style::new().fg(t.muted))),
            Line::default(),
            Line::from(vec![
                Span::styled(
                    "enter",
                    Style::new().fg(t.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "  run it here: pick a harness and a folder",
                    Style::new().fg(t.muted),
                ),
            ]),
            Line::from(Span::styled(
                format!("$ {}", Action::RunHere(o.name.clone()).command()),
                Style::new().fg(t.faint),
            )),
        ];
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(
                area.x,
                area.y + 1,
                area.width,
                area.height.saturating_sub(1),
            ),
        );
    }

    fn draw_session(&mut self, frame: &mut Frame, area: Rect, a: &Agent) {
        let t = self.theme;
        let shell_open = self.shell.as_ref().is_some_and(|s| s.agent == a.spec.name);
        let (log_area, shell_area) = if shell_open {
            let top = area.height / 2;
            (
                Rect::new(area.x, area.y, area.width, top),
                Some(Rect::new(
                    area.x,
                    area.y + top + 2,
                    area.width,
                    area.height.saturating_sub(top + 2),
                )),
            )
        } else {
            (area, None)
        };
        self.areas.session = log_area;

        let summary = match &a.session {
            Some(s) => Line::from(vec![
                Span::styled(
                    format!("{} ", status_text(a.status)),
                    status_style(&t, a.status),
                ),
                Span::styled(format!(" {}", s.step), Style::new().fg(t.text)),
                Span::styled(
                    format!("   {} · {}", s.usage, s.elapsed),
                    Style::new().fg(t.faint),
                ),
            ]),
            None => match &a.reason {
                Some(why) => Line::from(vec![
                    Span::styled(
                        format!("{} ", status_text(a.status)),
                        status_style(&t, a.status),
                    ),
                    Span::styled(format!(" {why}"), Style::new().fg(t.text)),
                ]),
                None => Line::from(vec![
                    Span::styled(
                        format!("{} ", status_text(a.status)),
                        status_style(&t, a.status),
                    ),
                    Span::styled(
                        format!(" no session · s to start, or `{CLI} run {}`", a.spec.name),
                        Style::new().fg(t.faint),
                    ),
                ]),
            },
        };
        let follow = if self.log_scroll == 0 {
            Span::styled("● following", Style::new().fg(t.faint))
        } else {
            Span::styled(
                format!("paused · {} newer · f to follow", self.log_scroll),
                Style::new().fg(t.warn),
            )
        };
        // The summary gives way to the follow state on the right.
        let room = log_area.width.saturating_sub(follow.width() as u16 + 2);
        frame.render_widget(summary, Rect::new(log_area.x, log_area.y, room, 1));
        frame.render_widget(
            Line::from(follow).right_aligned(),
            Rect::new(log_area.x, log_area.y, log_area.width, 1),
        );

        let body = Rect::new(
            log_area.x,
            log_area.y + 2,
            log_area.width,
            log_area.height.saturating_sub(2),
        );
        let width = body.width as usize;
        let lines: Vec<Line> = self
            .src
            .snapshot()
            .logs
            .iter()
            .filter(|l| l.agent == a.spec.name)
            .flat_map(|l| {
                let (bar, kind_color) = match l.kind {
                    LogKind::Prompt => ("▌", t.accent),
                    LogKind::Decision => ("▌", t.warn),
                    LogKind::Error => ("▌", t.err),
                    LogKind::Done => (" ", t.ok),
                    LogKind::Tool | LogKind::Plan => (" ", t.info),
                    _ => (" ", t.faint),
                };
                let text_color = if matches!(
                    l.kind,
                    LogKind::System | LogKind::Thought | LogKind::Harness
                ) {
                    t.muted
                } else {
                    t.text
                };
                // Still streaming: a caret where the next words land.
                let text = if l.partial {
                    format!("{}▍", l.text)
                } else {
                    l.text.clone()
                };
                let prefix = format!("{}  ", l.at);
                let indent = " ".repeat(prefix.chars().count() + 11);
                let wrapped = crate::tui::wrap(
                    vec![Span::styled(text, Style::new().fg(text_color))],
                    width,
                    &indent,
                );
                wrapped
                    .into_iter()
                    .enumerate()
                    .map(|(i, line)| {
                        let mut spans = if i == 0 {
                            vec![
                                Span::styled(prefix.clone(), Style::new().fg(t.faint)),
                                Span::styled(bar, Style::new().fg(kind_color)),
                                Span::styled(fit(l.kind.label(), 10), Style::new().fg(kind_color)),
                            ]
                        } else {
                            vec![]
                        };
                        // The first wrapped line carries the indent as its first span.
                        let rest: Vec<Span> = if i == 0 {
                            line.spans.into_iter().skip(1).collect()
                        } else {
                            line.spans
                        };
                        spans.extend(rest);
                        Line::from(spans)
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let height = body.height as usize;
        self.log_scroll = self.log_scroll.min(lines.len().saturating_sub(height));
        let end = lines.len() - self.log_scroll;
        let start = end.saturating_sub(height);
        if lines.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Nothing logged yet.",
                    Style::new().fg(t.faint),
                )),
                body,
            );
        } else {
            frame.render_widget(Paragraph::new(lines[start..end].to_vec()), body);
        }

        if let Some(r) = shell_area {
            self.draw_shell(frame, r);
        }
    }

    fn draw_shell(&mut self, frame: &mut Frame, r: Rect) {
        let t = self.theme;
        let Some(shell) = &self.shell else { return };
        self.areas.shell = r;
        frame.render_widget(
            Span::styled("─".repeat(r.width as usize), Style::new().fg(t.line)),
            Rect::new(r.x, r.y.saturating_sub(1), r.width, 1),
        );
        let focused = self.focus == Focus::Shell;
        let mut title = vec![
            Span::styled(
                "SHELL",
                Style::new()
                    .fg(if focused { t.accent } else { t.faint })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {} sandbox  ", shell.agent),
                Style::new().fg(t.muted),
            ),
        ];
        if !shell.pty {
            title.push(Span::styled(
                " DEMO transcript, not a real shell ",
                Style::new().fg(t.bg).bg(t.warn),
            ));
        } else if let Some(how) = self.src.pty().and_then(|p| p.exited.clone()) {
            title.push(Span::styled(
                format!("{how} · esc closes"),
                Style::new().fg(t.faint),
            ));
        } else {
            title.push(Span::styled(
                "esc closes · tab leaves",
                Style::new().fg(t.faint),
            ));
        }
        frame.render_widget(Line::from(title), Rect::new(r.x, r.y, r.width, 1));

        if shell.pty {
            let body = Rect::new(r.x, r.y + 1, r.width, r.height.saturating_sub(1));
            let size = (body.height.max(1), body.width.max(1));
            if size != shell.size {
                if let Some(s) = self.shell.as_mut() {
                    s.size = size;
                }
                self.src.pty_resize(size.0, size.1);
            }
            if let Some(pty) = self.src.pty() {
                let screen = pty.screen.screen();
                draw_screen(frame, &t, body, screen);
                if focused
                    && matches!(self.overlay, Overlay::None)
                    && !screen.hide_cursor()
                    && pty.exited.is_none()
                {
                    let (row, col) = screen.cursor_position();
                    if row < body.height && col < body.width {
                        frame.set_cursor_position(Position::new(body.x + col, body.y + row));
                    }
                }
            }
            return;
        }

        let body = Rect::new(r.x, r.y + 1, r.width, r.height.saturating_sub(2));
        let wrapped: Vec<Line> = shell
            .lines
            .iter()
            .flat_map(|l| {
                let style = if l.starts_with(&format!("{}$", shell.agent)) {
                    Style::new().fg(t.text)
                } else if l.contains("not permitted") || l.contains("blocked") {
                    Style::new().fg(t.err)
                } else {
                    Style::new().fg(t.muted)
                };
                crate::tui::wrap(
                    vec![Span::styled(l.clone(), style)],
                    body.width as usize,
                    "",
                )
            })
            .collect();
        let start = wrapped.len().saturating_sub(body.height as usize);
        frame.render_widget(Paragraph::new(wrapped[start..].to_vec()), body);
        let prompt = format!("{}$ {}", shell.agent, shell.input);
        let input = Rect::new(r.x, r.y + r.height.saturating_sub(1), r.width, 1);
        frame.render_widget(Span::styled(prompt.clone(), Style::new().fg(t.text)), input);
        if focused && matches!(self.overlay, Overlay::None) {
            frame.set_cursor_position(Position::new(
                input.x + prompt.chars().count() as u16,
                input.y,
            ));
        }
    }

    fn draw_spec(&mut self, frame: &mut Frame, area: Rect, a: &Agent) {
        let t = self.theme;
        let s = &a.spec;
        let col_w = (area.width / 2) as usize;
        // Every field of the protocol's table, in the form's sections: Basics, Rooms and
        // Limits on the left; Sandbox and Trust on the right.
        let section =
            |i: usize| {
                let mut lines = vec![heading(
                    &t,
                    form::SECTIONS[i],
                    None,
                    col_w.saturating_sub(2),
                )];
                for f in Field::all().filter(|f| form::section_of(*f) == i) {
                    if f.path() == "rooms" {
                        if s.rooms.is_empty() {
                            lines.push(Line::from(Span::styled(
                                "not in any room",
                                Style::new().fg(t.faint),
                            )));
                        }
                        lines.extend(s.rooms.iter().map(|r| {
                            Line::from(Span::styled(r.clone(), Style::new().fg(t.accent)))
                        }));
                        continue;
                    }
                    let v = spec::shown(s, f);
                    let v = if v.is_empty() { "–".to_owned() } else { v };
                    lines.push(Line::from(vec![
                        Span::styled(fit(&f.label().to_lowercase(), 15), Style::new().fg(t.faint)),
                        Span::styled(fit(&v, col_w.saturating_sub(18)), Style::new().fg(t.text)),
                    ]));
                }
                lines.push(Line::default());
                lines
            };
        let left: Vec<Line> = [0, 1, 3].into_iter().flat_map(section).collect();
        let right: Vec<Line> = [2, 4].into_iter().flat_map(section).collect();

        let h = area.height.saturating_sub(2);
        frame.render_widget(
            Paragraph::new(left),
            Rect::new(area.x, area.y, area.width / 2 - 2, h),
        );
        frame.render_widget(
            Paragraph::new(right),
            Rect::new(area.x + area.width / 2, area.y, area.width / 2, h),
        );
        frame.render_widget(
            Line::from(vec![
                Span::styled(
                    format!("$ {CLI} agent inspect {}", spec::quote(&s.name)),
                    Style::new().fg(t.faint),
                ),
                Span::styled("     e edit every field", Style::new().fg(t.muted)),
            ]),
            Rect::new(
                area.x,
                area.y + area.height.saturating_sub(1),
                area.width,
                1,
            ),
        );
    }

    fn draw_agent_decisions(&mut self, frame: &mut Frame, area: Rect, a: &Agent) {
        let t = self.theme;
        let mine: Vec<_> = self
            .src
            .snapshot()
            .decisions
            .iter()
            .filter(|d| d.agent == a.spec.name)
            .cloned()
            .collect();
        if mine.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    format!("{} isn't waiting on you.", a.spec.name),
                    Style::new().fg(t.faint),
                )),
                area,
            );
            return;
        }
        let focused = self.focus == Focus::Main;
        let mut lines = Vec::new();
        for (i, d) in mine.iter().enumerate() {
            let sel = i == self.decision_sel;
            let base = if sel && focused {
                Style::new().bg(t.accent_soft)
            } else {
                Style::new()
            };
            let y = area.y + lines.len() as u16;
            let bar = Span::styled(if sel { "▌ " } else { "  " }, base.fg(t.accent));
            lines.push(Line::from(vec![
                bar.clone(),
                Span::styled(
                    format!("{} {}", d.kind.symbol(), d.kind.label()),
                    base.fg(t.warn).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    fit(
                        &format!("   {} · {} · {} ago", d.id, d.room, d.age),
                        (area.width as usize).saturating_sub(16),
                    ),
                    base.fg(t.faint),
                ),
            ]));
            lines.push(Line::from(vec![
                bar.clone(),
                Span::styled(
                    fit(&d.prompt, (area.width as usize).saturating_sub(2)),
                    base.fg(t.text),
                ),
            ]));
            if let Some(c) = d.context.first() {
                lines.push(Line::from(vec![
                    bar,
                    Span::styled(
                        fit(&format!("┃ {c}"), (area.width as usize).saturating_sub(2)),
                        base.fg(t.muted),
                    ),
                ]));
            }
            self.areas.decisions.push((
                i,
                Rect::new(area.x, y, area.width, lines.len() as u16 - (y - area.y)),
            ));
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            "enter to answer · d for every agent's decisions",
            Style::new().fg(t.faint),
        )));
        frame.render_widget(Paragraph::new(lines), area);
    }

    /// The main area while browsing harnesses.
    fn draw_harness(&mut self, frame: &mut Frame, area: Rect) {
        let t = self.theme;
        self.areas.tabs.clear();
        self.areas.decisions.clear();
        self.areas.session = Rect::default();
        self.areas.shell = Rect::default();
        let snap = self.src.snapshot();
        let Some(h) = snap.harnesses.get(self.harness_sel) else {
            return;
        };
        let (state, color) = match (h.version.is_some(), h.enabled) {
            (false, _) => ("– not installed", t.faint),
            (true, true) => ("■ on", t.ok),
            (true, false) => ("□ off", t.muted),
        };
        let row0 = Rect::new(area.x, area.y, area.width, 1);
        frame.render_widget(
            Span::styled(
                h.name.clone(),
                Style::new().fg(t.text).add_modifier(Modifier::BOLD),
            ),
            row0,
        );
        frame.render_widget(
            Line::from(Span::styled(state, Style::new().fg(color))).right_aligned(),
            row0,
        );
        let using: Vec<String> = snap
            .agents
            .iter()
            .filter(|a| a.spec.harness == h.id)
            .map(|a| a.spec.name.clone())
            .collect();
        let kv = |k: &str, v: String| {
            Line::from(vec![
                Span::styled(fit(k, 14), Style::new().fg(t.faint)),
                Span::styled(v, Style::new().fg(t.text)),
            ])
        };
        let mut lines = vec![
            Line::from(Span::styled(
                format!("{} · {}", h.command, h.via),
                Style::new().fg(t.muted),
            )),
            Line::default(),
            Line::default(),
            kv("version", h.version.clone().unwrap_or_else(|| "–".into())),
            kv(
                "sign-in",
                match (&h.version, h.signed_in) {
                    (None, _) => "–".into(),
                    (Some(_), Some(true)) => "✓ signed in".into(),
                    (Some(_), Some(false)) => {
                        format!("! signed out · run `{}` once to sign in", h.command)
                    }
                    (Some(_), None) => "not checked".into(),
                },
            ),
        ];
        if let Some(var) = &h.token_env {
            lines.push(kv(
                "sandbox token",
                if h.token_stored {
                    format!("✓ stored · sandboxed sessions get {var}")
                } else {
                    format!("! none · sandboxed sessions need one ({var})")
                },
            ));
        }
        lines.push(kv(
            "agents",
            if using.is_empty() {
                "none".into()
            } else {
                using.join(", ")
            },
        ));
        if let Some(note) = &h.note {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                note.clone(),
                Style::new().fg(t.warn),
            )));
        }
        lines.push(Line::default());
        match (h.version.is_some(), h.enabled) {
            (false, _) => lines.push(Line::from(Span::styled(
                format!("Install guide: {}", h.install_url),
                Style::new().fg(t.accent),
            ))),
            (true, on) => {
                let a = if on {
                    Action::DisableHarness(h.id.clone())
                } else {
                    Action::EnableHarness(h.id.clone())
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        fit(
                            &format!("space  turn {}", if on { "off" } else { "on" }),
                            34,
                        ),
                        Style::new().fg(t.text),
                    ),
                    Span::styled(format!("$ {}", a.command()), Style::new().fg(t.faint)),
                ]));
            }
        }
        if h.token_env.is_some() {
            lines.push(Line::from(vec![
                Span::styled(
                    fit(
                        if h.token_stored {
                            "l      replace the token"
                        } else {
                            "l      sign in (store a token)"
                        },
                        34,
                    ),
                    Style::new().fg(t.text),
                ),
                Span::styled(
                    format!("$ {CLI} harness login {}", h.id),
                    Style::new().fg(t.faint),
                ),
            ]));
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(
                area.x,
                area.y + 1,
                area.width,
                area.height.saturating_sub(1),
            ),
        );
    }

    fn draw_note(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        let line = match &self.note {
            None => return,
            Some(n) if n.error => Line::from(vec![
                Span::styled(" ✗ ", Style::new().fg(t.err).add_modifier(Modifier::BOLD)),
                Span::styled(n.text.clone(), Style::new().fg(t.err)),
            ]),
            Some(n) => {
                let mut spans = vec![
                    Span::styled(" ✓ ", Style::new().fg(t.ok).add_modifier(Modifier::BOLD)),
                    Span::styled(n.text.clone(), Style::new().fg(t.muted)),
                ];
                if let Some(cmd) = &n.command {
                    spans.push(Span::styled("   same as   ", Style::new().fg(t.faint)));
                    spans.push(Span::styled(format!("$ {cmd}"), Style::new().fg(t.accent)));
                }
                Line::from(spans)
            }
        };
        frame.render_widget(line, area);
    }

    fn mode(&self) -> &'static str {
        match &self.overlay {
            Overlay::Form(_) => "FORM",
            Overlay::Palette(_) => "COMMANDS",
            Overlay::Decisions(_) => "DECISIONS",
            Overlay::Help => "HELP",
            Overlay::Prompt(_) => "ROOM",
            Overlay::Token(_) => "SIGN IN",
            Overlay::Confirm(_) => "CONFIRM",
            Overlay::None => match self.focus {
                Focus::Agents => "AGENTS",
                Focus::Harnesses => "HARNESSES",
                Focus::Shell => "SHELL",
                Focus::Main => match self.tab {
                    Tab::Session => "SESSION",
                    Tab::Spec => "SPEC",
                    Tab::Decisions => "DECISIONS",
                },
            },
        }
    }

    fn draw_bar(&self, frame: &mut Frame, area: Rect) {
        let t = &self.theme;
        frame.render_widget(Block::new().style(Style::new().bg(t.raised)), area);
        // An open overlay lists its own keys along its bottom edge.
        let pairs: &[(&str, &str)] = if !matches!(self.overlay, Overlay::None) {
            &[]
        } else {
            match self.focus {
                Focus::Agents => &[
                    ("↑↓", "select"),
                    ("s", "start/stop"),
                    ("r", "restart"),
                    ("e", "edit"),
                    ("a", "attach"),
                    ("x", "shell"),
                    ("+/-", "rooms"),
                ],
                Focus::Harnesses => &[("↑↓", "select"), ("space", "on/off"), ("l", "sign in")],
                Focus::Main => match self.tab {
                    Tab::Session => &[
                        ("↑↓", "scroll"),
                        ("f", "follow"),
                        ("1 2 3", "tabs"),
                        ("s", "start/stop"),
                    ],
                    Tab::Spec => &[("e", "edit"), ("1 2 3", "tabs")],
                    Tab::Decisions => &[("↑↓", "select"), ("enter", "answer"), ("1 2 3", "tabs")],
                },
                Focus::Shell => &[
                    ("type", "into the shell"),
                    ("tab", "leave"),
                    ("esc", "close shell"),
                ],
            }
        };
        let right = Line::from(
            hint_spans(
                t,
                &[
                    ("tab", "focus"),
                    ("ctrl+p", "commands"),
                    ("?", "help"),
                    ("q", "quit"),
                ],
            )
            .into_iter()
            .map(|s| s.patch_style(Style::new().bg(t.raised)))
            .collect::<Vec<_>>(),
        );
        let right_w = right.width() as u16;
        let mut spans = vec![Span::styled(
            format!(" {} ", self.mode()),
            Style::new()
                .fg(t.on_accent)
                .bg(t.accent_strong)
                .add_modifier(Modifier::BOLD),
        )];
        let room = area.width.saturating_sub(right_w + 2) as usize;
        let mut used = spans[0].width();
        // Context hints first; drop whole hints that would run into the global ones.
        for pair in pairs {
            let chunk = hint_spans(t, std::slice::from_ref(pair));
            let w: usize = chunk.iter().map(|s| s.width()).sum::<usize>() + 1;
            if used + w > room {
                break;
            }
            used += w;
            spans.extend(
                chunk
                    .into_iter()
                    .map(|s| s.patch_style(Style::new().bg(t.raised))),
            );
            spans.push(Span::styled(" ", Style::new().bg(t.raised)));
        }
        frame.render_widget(Line::from(spans), area);
        if area.width > right_w + 12 {
            frame.render_widget(right.right_aligned(), area);
        }
    }
}

/// Who the daemon is signed in as, and whether the Cortadis link is up.
fn account_line(m: &super::source::Machine) -> String {
    if let Some(msg) = &m.signed_out {
        return msg.clone();
    }
    let who = if m.signed_in_as.is_empty() {
        "not signed in".into()
    } else if m.signed_in_as.starts_with('@') || m.signed_in_as == "signed in" {
        if m.server.is_empty() {
            m.signed_in_as.clone()
        } else {
            format!("signed in as {} on {}", m.signed_in_as, m.server)
        }
    } else {
        m.signed_in_as.clone()
    };
    if m.link.is_empty() {
        who
    } else {
        format!("{who} · {}", m.link)
    }
}

/// Stopped, failed and paused agents start with `s`; the rest stop.
fn startable(s: Status) -> bool {
    matches!(s, Status::Stopped | Status::Failed | Status::Paused)
}

/// The sign-in column for a harness: the stored token sandboxed sessions need when it
/// takes one, else what the harness says.
fn sign_in(t: &Theme, h: &super::source::Harness) -> (&'static str, ratatui::style::Color) {
    match (&h.version, &h.token_env, h.signed_in) {
        (None, ..) => ("not installed", t.faint),
        (Some(_), Some(_), _) if h.token_stored => ("✓ signed in", t.muted),
        (Some(_), Some(_), _) => ("! no token", t.warn),
        (Some(_), None, Some(true)) => ("✓ signed in", t.muted),
        (Some(_), None, Some(false)) => ("! signed out", t.warn),
        (Some(_), None, None) => ("", t.faint),
    }
}

/// The bytes a terminal sends for a key, for the sandbox shell.
pub fn key_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut out = match key.code {
        KeyCode::Char(c) if ctrl && c.is_ascii_alphabetic() => {
            vec![(c.to_ascii_lowercase() as u8) & 0x1f]
        }
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        _ => return None,
    };
    if alt {
        out.insert(0, 0x1b);
    }
    Some(out)
}

fn vt_color(c: vt100::Color, default: ratatui::style::Color) -> ratatui::style::Color {
    use ratatui::style::Color;
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// The shell's terminal screen, cell by cell, in the theme's colours where it uses the
/// defaults.
fn draw_screen(frame: &mut Frame, t: &Theme, area: Rect, screen: &vt100::Screen) {
    let buf = frame.buffer_mut();
    let (rows, cols) = screen.size();
    for row in 0..rows.min(area.height) {
        for col in 0..cols.min(area.width) {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let mut style = Style::new()
                .fg(vt_color(cell.fgcolor(), t.text))
                .bg(vt_color(cell.bgcolor(), t.bg));
            if cell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if cell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            if cell.inverse() {
                style = style.add_modifier(Modifier::REVERSED);
            }
            if cell.is_wide_continuation() {
                continue;
            }
            let text = cell.contents();
            let c = &mut buf[(area.x + col, area.y + row)];
            c.set_symbol(if text.is_empty() { " " } else { &text });
            c.set_style(style);
        }
    }
}

/// The whole screen when the daemon isn't there: what's wrong, how to start it for this
/// build, and when it tries again.
fn draw_down(
    frame: &mut Frame,
    t: &Theme,
    area: Rect,
    reason: &str,
    retry_in: Option<std::time::Duration>,
) {
    let daemon = crate::daemon::DAEMON;
    frame.render_widget(
        Line::from(vec![
            Span::styled(
                " ◆ cortadis",
                Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled("   ○ no daemon", Style::new().fg(t.err)),
        ]),
        Rect::new(area.x, area.y, area.width, 1),
    );
    let retry = match retry_in {
        Some(d) if d.as_secs() >= 1 => format!("Trying again in {}s, or press r now.", d.as_secs()),
        Some(_) => "Trying again…".to_owned(),
        None => "Press r to try again.".to_owned(),
    };
    let install = format!("  $ {CLI} daemon install");
    let run = format!("  $ {daemon} &");
    let col = install.chars().count().max(run.chars().count()) + 3;
    // The failure says "not running (nothing is listening on ...)": the part in brackets
    // is the news here.
    let detail = reason
        .split_once(" (")
        .map_or(reason, |(_, rest)| rest.trim_end_matches(')'));
    let detail = format!("{}{}", detail[..1].to_uppercase(), &detail[1..]);
    let lines = vec![
        Line::from(Span::styled(
            "The Cortadis daemon isn't running",
            Style::new().fg(t.text).add_modifier(Modifier::BOLD),
        )),
        Line::default(),
        Line::from(Span::styled(format!("{detail}."), Style::new().fg(t.muted))),
        Line::default(),
        Line::from(Span::styled(
            "Start it with one of these, in another terminal:",
            Style::new().fg(t.muted),
        )),
        Line::default(),
        Line::from(vec![
            Span::styled(fit(&install, col), Style::new().fg(t.accent)),
            Span::styled(
                "a login service that keeps it running",
                Style::new().fg(t.faint),
            ),
        ]),
        Line::from(vec![
            Span::styled(fit(&run, col), Style::new().fg(t.accent)),
            Span::styled("just for this session", Style::new().fg(t.faint)),
        ]),
        Line::default(),
        Line::from(Span::styled(retry, Style::new().fg(t.faint))),
    ];
    let w = 84u16.min(area.width.saturating_sub(4));
    let box_area = centered(
        Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(2),
        ),
        w,
        lines.len() as u16 + 2,
    );
    frame.render_widget(
        Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
        box_area,
    );
    let bar = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
    frame.render_widget(Block::new().style(Style::new().bg(t.raised)), bar);
    frame.render_widget(
        Line::from(
            std::iter::once(Span::styled(
                " NO DAEMON ",
                Style::new()
                    .fg(t.on_accent)
                    .bg(t.accent_strong)
                    .add_modifier(Modifier::BOLD),
            ))
            .chain(
                hint_spans(
                    t,
                    &[("r", "retry now"), ("t", "light / dark"), ("q", "quit")],
                )
                .into_iter()
                .map(|s| s.patch_style(Style::new().bg(t.raised))),
            )
            .collect::<Vec<_>>(),
        ),
        bar,
    );
}

fn draw_token(frame: &mut Frame, t: &Theme, area: Rect, p: &TokenPrompt) {
    let box_area = centered(area, 72, 10);
    frame.render_widget(Clear, box_area);
    let block = modal(t, &format!("Sign in {}", p.name))
        .title_bottom(hints(t, &[("enter", "store"), ("esc", "cancel")]));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let how = match p.harness.as_str() {
        "claude-code" => "Paste the token from `claude setup-token`.",
        "codex" => "Paste an OpenAI API key.",
        "pi" => "Paste an Anthropic API key, or sign in with `pi` (`/login`).",
        _ => "Paste its sign-in token.",
    };
    let dots = "•".repeat(p.input.chars().count().min(40));
    let lines = vec![
        Line::from(Span::styled(how, Style::new().fg(t.muted))),
        Line::from(Span::styled(
            format!(
                "Sandboxed sessions get it as {}; it is never shown again.",
                p.token_env
            ),
            Style::new().fg(t.faint),
        )),
        Line::default(),
        Line::from(vec![
            Span::styled("Token  ", Style::new().fg(t.faint)),
            Span::styled(
                fit(&format!("{dots}▏"), 44),
                Style::new().fg(t.text).bg(t.selected),
            ),
        ]),
        Line::default(),
        Line::from(Span::styled(
            format!("$ {CLI} harness login {}", p.harness),
            Style::new().fg(t.accent),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_confirm(frame: &mut Frame, t: &Theme, area: Rect, c: &Confirm) {
    let text_lines: Vec<&str> = c.text.lines().collect();
    let h = (text_lines.len() as u16 + 6).clamp(7, area.height.saturating_sub(2));
    let box_area = centered(area, 72, h);
    frame.render_widget(Clear, box_area);
    let block = modal(t, "Are you sure?")
        .title_bottom(hints(t, &[("y / enter", "yes"), ("n / esc", "no")]));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let mut lines: Vec<Line> = text_lines
        .into_iter()
        .map(|l| Line::from(Span::styled(l.to_string(), Style::new().fg(t.text))))
        .collect();
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        format!("$ {}", c.action.command()),
        Style::new().fg(t.accent),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

type Keys = &'static [(&'static str, &'static str)];

const HELP: &[(&str, Keys)] = &[
    (
        "Anywhere",
        &[
            ("ctrl+p or :", "command palette"),
            ("tab / shift+tab", "move focus"),
            ("1 2 3, [ ]", "session, spec, decisions"),
            ("d", "every decision waiting"),
            ("n", "new agent"),
            ("t", "light / dark"),
            ("q, ctrl+c", "quit"),
        ],
    ),
    (
        "Agents",
        &[
            ("↑ ↓ or j k", "select"),
            ("enter or e", "edit every field"),
            ("s", "start or stop"),
            ("r", "restart"),
            ("c", "cancel the current turn"),
            ("+ / -", "join / leave a room"),
            ("a", "attach to the live session"),
            ("x", "shell in its sandbox"),
            ("D", "delete the agent"),
            ("ctrl+p", "trust git settings (and every other command)"),
            ("enter on a dimmed one", "run it here"),
        ],
    ),
    (
        "Session",
        &[
            ("↑ ↓, pgup pgdn", "scroll back"),
            ("f or end", "follow live"),
        ],
    ),
    (
        "Harnesses",
        &[
            ("space or enter", "turn on or off"),
            ("l", "sign in (store a token)"),
        ],
    ),
    (
        "Decisions",
        &[
            ("↑ ↓", "next decision"),
            ("← → or 1-9", "choose"),
            ("enter", "answer"),
            ("y / n", "approve / deny"),
        ],
    ),
    (
        "Form",
        &[
            ("↑ ↓ tab", "field"),
            ("pgup pgdn", "section"),
            ("← → space", "change a choice"),
            ("enter on + add", "add a row"),
            ("del", "remove a row"),
            ("ctrl+s", "save"),
        ],
    ),
    (
        "Mouse",
        &[
            ("click", "select, switch tab, press"),
            ("click again", "toggle a harness, open a decision"),
            ("wheel", "scroll the session"),
        ],
    ),
];

fn draw_help(frame: &mut Frame, t: &Theme, area: Rect) {
    let (left, right) = HELP.split_at(4);
    let height = |part: &[(&str, Keys)]| part.iter().map(|(_, keys)| keys.len() + 2).sum::<usize>();
    let rows = height(left).max(height(right));
    let box_area = centered(area, 110, rows as u16 + 3);
    frame.render_widget(Clear, box_area);
    let block = modal(t, "Keys").title_bottom(hints(t, &[("any key", "close")]));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let half = inner.width / 2;
    for (i, part) in [left, right].into_iter().enumerate() {
        let mut lines = Vec::new();
        for (section, keys) in part {
            lines.push(Line::from(Span::styled(
                section.to_uppercase(),
                Style::new().fg(t.faint).add_modifier(Modifier::BOLD),
            )));
            for (k, what) in *keys {
                lines.push(Line::from(vec![
                    Span::styled(fit(k, 18), Style::new().fg(t.accent)),
                    Span::styled((*what).to_owned(), Style::new().fg(t.muted)),
                ]));
            }
            lines.push(Line::default());
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(inner.x + half * i as u16, inner.y, half, inner.height),
        );
    }
}

fn draw_prompt(frame: &mut Frame, t: &Theme, area: Rect, p: &Prompt) {
    let box_area = centered(area, 64, 8);
    frame.render_widget(Clear, box_area);
    let title = if p.join {
        format!("Add {} to a room", p.agent)
    } else {
        format!("Remove {} from a room", p.agent)
    };
    let block = modal(t, &title).title_bottom(hints(t, &[("enter", "confirm"), ("esc", "cancel")]));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let mut lines = Vec::new();
    if p.join {
        lines.push(Line::from(vec![
            Span::styled("Room   ", Style::new().fg(t.faint)),
            Span::styled(
                fit(&format!("{}▏", p.input), 30),
                Style::new().fg(t.text).bg(t.selected),
            ),
        ]));
        lines.push(Line::default());
        lines.push(match &p.error {
            Some(e) => Line::from(Span::styled(format!("✗ {e}"), Style::new().fg(t.err))),
            None => Line::from(Span::styled(
                format!("$ {CLI} agent join {} {}", p.agent, spec::quote(&p.input)),
                Style::new().fg(t.accent),
            )),
        });
    } else {
        let mut spans = vec![Span::styled("Room   ", Style::new().fg(t.faint))];
        for (i, r) in p.options.iter().enumerate() {
            let picked = i == p.pick;
            let style = if picked {
                Style::new()
                    .fg(t.on_accent)
                    .bg(t.accent_strong)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(t.text).bg(t.selected)
            };
            spans.push(Span::styled(format!(" {r} "), style));
            spans.push(Span::raw("  "));
        }
        lines.push(Line::from(spans));
        lines.push(Line::default());
        if let Some(r) = p.options.get(p.pick) {
            lines.push(Line::from(Span::styled(
                format!("$ {CLI} agent leave {} {}", p.agent, spec::quote(r)),
                Style::new().fg(t.accent),
            )));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
