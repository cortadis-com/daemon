//! `cortadis chat` in a terminal: a full-screen room. Messages are grouped by sender and
//! wrapped, with light Markdown (`code`, **bold**, fenced blocks); blocks show as one-line
//! cards, streaming replies grow in place, and the input sits in a box at the bottom.
//!
//! Images: hover a picture card with the mouse (or press Ctrl-P to step through them) and
//! a preview opens, drawn with the terminal's own graphics (iTerm2, Kitty, WezTerm,
//! Ghostty, sixel) or with colored half-blocks elsewhere.
//!
//! Only for a real terminal: piped output and `--json` keep the line-per-message stream,
//! which is what agents and scripts read.

use crate::api::{self, Api};
use crate::rooms::{self, Names};
use crate::socket::Socket;
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use ratatui_image::StatefulImage;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use rtp::{Envelope, MessageType, RoomId, Trust};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

/// How long someone shows as typing after their last typing signal.
const TYPING_FOR: Duration = Duration::from_secs(6);
/// How often this client tells the room you are typing, at most.
const TYPING_EVERY: Duration = Duration::from_secs(3);
/// A new header starts after this long, even from the same sender.
const GROUP_GAP_MINUTES: i64 = 5;

const AGENT: Color = Color::Magenta;
const PERSON: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;

enum Picture {
    Loading,
    Ready(Box<StatefulProtocol>),
    Failed(String),
}

struct App {
    room: RoomId,
    title: String,
    server: String,
    names: Names,
    me: String,
    messages: Vec<Envelope>,
    input: Vec<char>,
    cursor: usize,
    /// Lines scrolled up from the bottom; 0 follows new messages.
    scroll: usize,
    unseen: usize,
    typing: HashMap<String, Instant>,
    typed_at: Option<Instant>,
    status: Option<String>,
    picker: Picker,
    pictures: HashMap<String, Picture>,
    /// The image whose preview is open: hovered, or picked with Ctrl-P.
    preview: Option<String>,
    /// From the last draw: the chat area and, for each visible row, the image on it.
    chat_area: Rect,
    image_rows: Vec<Option<String>>,
}

/// A file block that is an image: (file id, name).
fn image_of(msg: &Envelope) -> Option<(String, String)> {
    if msg.kind != MessageType::Block || api::str_of(&msg.body, "block") != "file" {
        return None;
    }
    let kind = api::str_of(&msg.body, "kind");
    let media = api::str_of(&msg.body, "media_type");
    if kind != "image" && !media.starts_with("image/") {
        return None;
    }
    let file = api::str_of(&msg.body, "file");
    (!file.is_empty()).then(|| (file.to_owned(), api::str_of(&msg.body, "name").to_owned()))
}

fn handle_style(handle: &str) -> Style {
    Style::new().fg(if handle.contains('/') { AGENT } else { PERSON })
}

/// Inline Markdown in one line of text: `code`, **bold**, and @mentions colored by kind.
fn inline(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next = [rest.find('`'), rest.find("**"), rest.find('@')]
            .into_iter()
            .flatten()
            .min();
        let Some(at) = next else {
            spans.push(Span::raw(rest.to_owned()));
            break;
        };
        if at > 0 {
            spans.push(Span::raw(rest[..at].to_owned()));
        }
        let tail = &rest[at..];
        if let Some(code) = tail.strip_prefix('`').and_then(|t| t.split_once('`')) {
            spans.push(Span::styled(
                code.0.to_owned(),
                Style::new().fg(Color::Yellow),
            ));
            rest = code.1;
        } else if let Some(bold) = tail.strip_prefix("**").and_then(|t| t.split_once("**")) {
            spans.push(Span::styled(
                bold.0.to_owned(),
                Style::new().add_modifier(Modifier::BOLD),
            ));
            rest = bold.1;
        } else if let Some(name) = tail.strip_prefix('@') {
            let end = name
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '/')))
                .map_or(tail.len(), |i| i + 1);
            let handle = &tail[..end];
            spans.push(Span::styled(
                handle.to_owned(),
                handle_style(handle).add_modifier(Modifier::BOLD),
            ));
            rest = &tail[end..];
        } else {
            // A lone marker: keep it as text.
            let len = tail.chars().next().map_or(1, char::len_utf8);
            spans.push(Span::raw(tail[..len].to_owned()));
            rest = &tail[len..];
        }
    }
    spans
}

/// Word-wrap styled spans to `width` columns, starting every line with `indent`.
pub(crate) fn wrap(spans: Vec<Span<'static>>, width: usize, indent: &str) -> Vec<Line<'static>> {
    let room = width.saturating_sub(indent.width()).max(8);
    let mut lines = Vec::new();
    let mut line: Vec<Span<'static>> = vec![Span::raw(indent.to_owned())];
    let mut used = 0;
    for span in spans {
        let style = span.style;
        // Words keep their trailing spaces, so wrapping happens between them.
        for word in span.content.split_inclusive(' ') {
            let mut word = word.to_owned();
            loop {
                let w = word.width();
                if used + w <= room {
                    used += w;
                    line.push(Span::styled(word, style));
                    break;
                }
                if used > 0 {
                    lines.push(Line::from(std::mem::replace(
                        &mut line,
                        vec![Span::raw(indent.to_owned())],
                    )));
                    used = 0;
                    continue;
                }
                // A word longer than the line: break it.
                let mut cut = String::new();
                let mut rest = String::new();
                for c in word.chars() {
                    if rest.is_empty() && (cut.clone() + &c.to_string()).width() <= room {
                        cut.push(c);
                    } else {
                        rest.push(c);
                    }
                }
                line.push(Span::styled(cut, style));
                lines.push(Line::from(std::mem::replace(
                    &mut line,
                    vec![Span::raw(indent.to_owned())],
                )));
                word = rest;
            }
        }
    }
    if line.len() > 1 || lines.is_empty() {
        lines.push(Line::from(line));
    }
    lines
}

impl App {
    fn sender(&self, msg: &Envelope) -> String {
        msg.from_handle
            .as_deref()
            .map(rooms::at)
            .unwrap_or_else(|| self.names.of(msg.from.as_str()))
    }

    /// Every message as screen lines, with the image (if any) on each line.
    fn lines(&self, width: usize) -> (Vec<Line<'static>>, Vec<Option<String>>) {
        let mut out: Vec<Line<'static>> = Vec::new();
        let mut images: Vec<Option<String>> = Vec::new();
        let mut last: Option<(String, chrono::DateTime<chrono::Utc>)> = None;
        for msg in &self.messages {
            let at = msg
                .at
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string();
            if msg.kind == MessageType::Event {
                out.push(Line::default());
                images.push(None);
                for l in wrap(
                    vec![Span::styled(
                        format!("• {}  {at}", rooms::text_of(msg)),
                        Style::new().fg(MUTED).italic(),
                    )],
                    width,
                    "  ",
                ) {
                    out.push(l);
                    images.push(None);
                }
                last = None;
                continue;
            }
            let from = self.sender(msg);
            let new_group = last.as_ref().is_none_or(|(who, when)| {
                *who != from || (msg.at - *when).num_minutes() >= GROUP_GAP_MINUTES
            });
            if new_group {
                out.push(Line::default());
                images.push(None);
                let mut header = vec![Span::styled(
                    from.clone(),
                    handle_style(&from).add_modifier(Modifier::BOLD),
                )];
                if from == self.me {
                    header.push(Span::styled(" (you)", Style::new().fg(MUTED)));
                }
                if msg.trust == Trust::Untrusted {
                    header.push(Span::styled(" untrusted", Style::new().fg(Color::Red)));
                }
                header.push(Span::styled(format!("  {at}"), Style::new().fg(MUTED)));
                out.push(Line::from(header));
                images.push(None);
            }
            last = Some((from, msg.at));
            match msg.kind {
                MessageType::Block => {
                    let block = api::str_of(&msg.body, "block");
                    let (icon, hint, image) = match image_of(msg) {
                        Some((file, _)) => ("🖼 ", "  hover or Ctrl-P to preview", Some(file)),
                        None => ("▣ ", "", None),
                    };
                    let card = vec![
                        Span::styled(icon.to_owned(), Style::new().fg(Color::Blue)),
                        Span::styled(format!("{block} "), Style::new().bold()),
                        Span::raw(msg.summary.clone()),
                        Span::styled(hint.to_owned(), Style::new().fg(MUTED)),
                    ];
                    for l in wrap(card, width, "  ") {
                        out.push(l);
                        images.push(image.clone());
                    }
                }
                _ => {
                    let text = if msg.kind == MessageType::Text {
                        rooms::text_of(msg)
                    } else {
                        msg.summary.clone()
                    };
                    let mut code = false;
                    for raw in text.lines() {
                        if raw.trim_start().starts_with("```") {
                            code = !code;
                            continue;
                        }
                        let spans = if code {
                            vec![Span::styled(
                                format!("│ {raw}"),
                                Style::new().fg(Color::Yellow),
                            )]
                        } else if let Some(item) =
                            raw.strip_prefix("- ").or_else(|| raw.strip_prefix("* "))
                        {
                            let mut s = vec![Span::raw("• ")];
                            s.extend(inline(item));
                            s
                        } else {
                            inline(raw)
                        };
                        for l in wrap(spans, width, "  ") {
                            out.push(l);
                            images.push(None);
                        }
                    }
                    if msg.streaming {
                        out.push(Line::from(Span::styled("  ▍", Style::new().fg(MUTED))));
                        images.push(None);
                    }
                }
            }
        }
        (out, images)
    }

    fn input_text(&self) -> String {
        self.input.iter().collect()
    }

    fn typing_line(&self) -> Option<String> {
        let now = Instant::now();
        let who: Vec<&String> = self
            .typing
            .iter()
            .filter(|(h, at)| now.duration_since(**at) < TYPING_FOR && **h != self.me)
            .map(|(h, _)| h)
            .collect();
        match who.as_slice() {
            [] => None,
            [one] => Some(format!("{one} is typing…")),
            [a, b] => Some(format!("{a} and {b} are typing…")),
            [a, rest @ ..] => Some(format!("{a} and {} others are typing…", rest.len())),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let input_lines = (self.input_text().lines().count().max(1) as u16).min(6);
        let [head, chat, typing, input] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(input_lines + 2),
        ])
        .areas(frame.area());

        frame.render_widget(
            Line::from(vec![
                Span::styled(
                    format!(" #{} ", self.title),
                    Style::new().bold().fg(Color::Blue),
                ),
                Span::styled(format!(" {} ", self.server), Style::new().fg(MUTED)),
                Span::styled(
                    self.status.clone().unwrap_or_default(),
                    Style::new().fg(Color::Yellow),
                ),
            ]),
            head,
        );

        let (lines, images) = self.lines(chat.width as usize);
        let height = chat.height as usize;
        let max_scroll = lines.len().saturating_sub(height);
        self.scroll = self.scroll.min(max_scroll);
        let end = lines.len() - self.scroll;
        let start = end.saturating_sub(height);
        // Short histories sit at the bottom, like any chat.
        let pad = height.saturating_sub(end - start);
        let mut visible: Vec<Line> = vec![Line::default(); pad];
        visible.extend(lines[start..end].iter().cloned());
        self.image_rows = std::iter::repeat_n(None, pad)
            .chain(images[start..end].iter().cloned())
            .collect();
        self.chat_area = chat;
        frame.render_widget(Paragraph::new(visible), chat);

        let typing_text = self.typing_line().unwrap_or_default();
        frame.render_widget(
            Line::from(Span::styled(
                format!("  {typing_text}"),
                Style::new().fg(MUTED).italic(),
            )),
            typing,
        );

        // The fuller hint when it fits, the short one when it doesn't.
        let hint = if input.width >= 84 {
            " enter send · alt+enter newline · pgup/pgdn scroll · ctrl-p images · esc leave "
        } else {
            " ⏎ send · ⌥⏎ newline · pgup/dn · ^p images · esc "
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(Style::new().fg(MUTED))
            .title(Span::styled(
                format!(" Message #{} ", self.title),
                Style::new().fg(Color::Blue),
            ))
            .title_bottom(Line::from(Span::styled(hint, Style::new().fg(MUTED))));
        if self.scroll > 0 {
            let note = if self.unseen > 0 {
                format!(" ↓ {} new · end to jump ", self.unseen)
            } else {
                " ↓ end to jump ".to_owned()
            };
            block = block.title(
                Line::from(Span::styled(note, Style::new().fg(Color::Yellow).bold()))
                    .right_aligned(),
            );
        }
        let inner = block.inner(input);
        frame.render_widget(block, input);
        let text = self.input_text();
        let shown: Vec<Line> = if text.is_empty() {
            vec![Line::from(Span::styled(
                "Write a message…",
                Style::new().fg(MUTED),
            ))]
        } else {
            text.split('\n').map(|l| Line::raw(l.to_owned())).collect()
        };
        let skip = shown.len().saturating_sub(inner.height as usize);
        frame.render_widget(Paragraph::new(shown[skip..].to_vec()), inner);
        // The cursor: its line and column within the input, after the lines scrolled off.
        let before: String = self.input[..self.cursor].iter().collect();
        let row = before.matches('\n').count().saturating_sub(skip) as u16;
        let col = before.rsplit('\n').next().unwrap_or("").width() as u16;
        frame.set_cursor_position(Position::new(
            inner.x + col.min(inner.width.saturating_sub(1)),
            inner.y + row.min(inner.height.saturating_sub(1)),
        ));

        if let Some(file) = self.preview.clone() {
            self.draw_preview(frame, chat, &file);
        }
    }

    fn draw_preview(&mut self, frame: &mut Frame, chat: Rect, file: &str) {
        let w = (chat.width * 3 / 5).max(20).min(chat.width);
        let h = (chat.height * 4 / 5).max(8).min(chat.height);
        let area = Rect::new(chat.x + chat.width - w, chat.y, w, h);
        frame.render_widget(Clear, area);
        let name = self
            .messages
            .iter()
            .filter_map(image_of)
            .find(|(id, _)| id == file)
            .map(|(_, name)| name)
            .unwrap_or_default();
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(Color::Blue))
            .title(Span::styled(format!(" {name} "), Style::new().bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        match self.pictures.get_mut(file) {
            Some(Picture::Ready(protocol)) => {
                frame.render_stateful_widget(
                    StatefulImage::<StatefulProtocol>::new(),
                    inner,
                    protocol.as_mut(),
                );
            }
            Some(Picture::Failed(why)) => {
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        format!("Couldn't load it: {why}"),
                        Style::new().fg(Color::Red),
                    ))),
                    inner,
                );
            }
            _ => frame.render_widget(
                Paragraph::new(Line::from(Span::styled("Loading…", Style::new().fg(MUTED)))),
                inner,
            ),
        }
    }

    /// Keep the view still for someone reading back; count what they haven't seen.
    fn arrived(&mut self, msg: Envelope) {
        if let Some(i) = self.messages.iter().position(|m| m.id == msg.id) {
            self.messages[i] = msg;
            return;
        }
        if self.scroll > 0 {
            self.unseen += 1;
        }
        self.typing.remove(&self.sender(&msg));
        self.messages.push(msg);
    }
}

/// Fetch an image's display version and decode it, off the UI loop.
fn load_picture(
    api: Api,
    file: String,
    tx: mpsc::UnboundedSender<(String, Result<image::DynamicImage, String>)>,
) {
    tokio::spawn(async move {
        let result = async {
            let resp = api
                .get(&format!("/files/{file}"))
                .await
                .map_err(|e| e.to_string())?;
            let f = resp.get("file").cloned().unwrap_or(Value::Null);
            let url = ["display_url", "original_url"]
                .iter()
                .map(|k| api::str_of(&f, k))
                .find(|u| !u.is_empty())
                .ok_or("it isn't ready yet")?
                .to_owned();
            let bytes = reqwest::get(&url)
                .await
                .map_err(|e| e.to_string())?
                .bytes()
                .await
                .map_err(|e| e.to_string())?;
            image::load_from_memory(&bytes).map_err(|e| e.to_string())
        }
        .await;
        let _ = tx.send((file, result));
    });
}

pub async fn run(
    api: &Api,
    room: &RoomId,
    title: &str,
    server: &str,
    socket_url: &str,
    token: &str,
) -> anyhow::Result<()> {
    let names = crate::chat::names_for(api, room).await;
    let me = api
        .get("/me")
        .await
        .map(|me| rooms::at(api::str_of(&me, "handle")))
        .unwrap_or_default();
    let history = crate::chat::latest(api, room, 100).await?;
    let mut last = history.last().and_then(|m| m.seq);
    let mut ws: Socket = crate::socket::connect(socket_url, token).await?;
    ws.subscribe(room.as_str(), last).await?;
    let ws = Some(ws);

    let mut terminal = ratatui::init();
    crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
    // Ask the terminal what graphics it supports; half-blocks work everywhere else.
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));
    let mut app = App {
        room: room.clone(),
        title: title.trim_start_matches('#').to_owned(),
        server: server.to_owned(),
        names,
        me,
        messages: history,
        input: Vec::new(),
        cursor: 0,
        scroll: 0,
        unseen: 0,
        typing: HashMap::new(),
        typed_at: None,
        status: None,
        picker,
        pictures: HashMap::new(),
        preview: None,
        chat_area: Rect::default(),
        image_rows: Vec::new(),
    };
    let result = run_loop(
        &mut terminal,
        &mut app,
        api,
        Link {
            url: socket_url,
            token,
            ws,
        },
        &mut last,
    )
    .await;
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// The connection, and how to make it again. `ws` is None between a drop and the next
/// successful reconnect.
struct Link<'a> {
    url: &'a str,
    token: &'a str,
    ws: Option<Socket>,
}

/// The longest wait between reconnect attempts.
const RETRY_MAX: Duration = Duration::from_secs(15);

async fn run_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    api: &Api,
    mut link: Link<'_>,
    last: &mut Option<i64>,
) -> anyhow::Result<()> {
    let mut keys = EventStream::new();
    // A dropped connection (a deploy, a network blip, an idle proxy) reconnects and
    // resubscribes from the last message seen, so nothing in between is missed.
    let mut retry_at = tokio::time::Instant::now();
    let mut backoff = Duration::from_secs(1);
    let (tx, mut loaded) = mpsc::unbounded_channel();
    // Redraw at least this often, so typing notes expire on time.
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        terminal.draw(|f| app.draw(f))?;
        tokio::select! {
            _ = tick.tick() => {}
            Some((file, result)) = loaded.recv() => {
                let picture = match result {
                    Ok(img) => Picture::Ready(Box::new(app.picker.new_resize_protocol(img))),
                    Err(why) => Picture::Failed(why),
                };
                app.pictures.insert(file, picture);
            }
            _ = tokio::time::sleep_until(retry_at), if link.ws.is_none() => {
                let attempt = async {
                    let mut ws = crate::socket::connect(link.url, link.token).await?;
                    ws.subscribe(app.room.as_str(), *last).await?;
                    anyhow::Ok(ws)
                }
                .await;
                match attempt {
                    Ok(ws) => {
                        link.ws = Some(ws);
                        backoff = Duration::from_secs(1);
                        app.status = None;
                    }
                    Err(_) => {
                        backoff = (backoff * 2).min(RETRY_MAX);
                        retry_at = tokio::time::Instant::now() + backoff;
                        app.status = Some(format!("offline · retrying in {}s", backoff.as_secs()));
                    }
                }
            }
            frame = async {
                match link.ws.as_mut() {
                    Some(ws) => ws.next().await,
                    None => std::future::pending().await,
                }
            } => {
                let frame = match frame {
                    Some(Ok(frame)) => frame,
                    // Closed or failed: drop it and reconnect shortly.
                    _ => {
                        link.ws = None;
                        retry_at = tokio::time::Instant::now() + backoff;
                        app.status = Some("reconnecting…".into());
                        continue;
                    }
                };
                match api::str_of(&frame, "op") {
                    "event" | "edited" => {
                        let msg: Envelope = serde_json::from_value(frame["message"].clone())?;
                        if msg.room == app.room {
                            if msg.seq > *last {
                                *last = msg.seq;
                            }
                            app.arrived(msg);
                        }
                    }
                    "typing" if api::str_of(&frame, "room") == app.room.as_str() => {
                        let who = app.names.of(api::str_of(&frame, "from"));
                        app.typing.insert(who, Instant::now());
                    }
                    "error" => app.status = Some(api::str_of(&frame, "message").to_owned()),
                    "unsubscribed" => anyhow::bail!("removed from the room"),
                    _ => {}
                }
            }
            event = keys.next() => {
                let Some(event) = event else { return Ok(()) };
                match event? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if !on_key(app, api, link.ws.as_mut(), key, &tx).await? {
                            return Ok(());
                        }
                    }
                    Event::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::ScrollUp => app.scroll += 3,
                        MouseEventKind::ScrollDown => {
                            app.scroll = app.scroll.saturating_sub(3);
                            if app.scroll == 0 {
                                app.unseen = 0;
                            }
                        }
                        MouseEventKind::Moved => {
                            let area = app.chat_area;
                            let inside = mouse.column >= area.x && mouse.column < area.x + area.width && mouse.row >= area.y && mouse.row < area.y + area.height;
                            let hovered = inside
                                .then(|| app.image_rows.get((mouse.row - area.y) as usize).cloned().flatten())
                                .flatten();
                            if let Some(file) = &hovered {
                                if !app.pictures.contains_key(file) {
                                    app.pictures.insert(file.clone(), Picture::Loading);
                                    load_picture(api.clone(), file.clone(), tx.clone());
                                }
                                app.preview = hovered;
                            } else if inside {
                                app.preview = None;
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }
}

/// One key. Returns false to leave.
async fn on_key(
    app: &mut App,
    api: &Api,
    ws: Option<&mut Socket>,
    key: KeyEvent,
    tx: &mpsc::UnboundedSender<(String, Result<image::DynamicImage, String>)>,
) -> anyhow::Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc if app.preview.is_some() => app.preview = None,
        KeyCode::Esc => return Ok(false),
        KeyCode::Char('c') if ctrl => return Ok(false),
        KeyCode::Char('d') if ctrl && app.input.is_empty() => return Ok(false),
        KeyCode::Char('p') if ctrl => {
            // Step through the room's images, newest first.
            let files: Vec<String> = app
                .messages
                .iter()
                .rev()
                .filter_map(image_of)
                .map(|(id, _)| id)
                .collect();
            let next = match &app.preview {
                Some(cur) => files
                    .iter()
                    .position(|f| f == cur)
                    .and_then(|i| files.get(i + 1))
                    .cloned(),
                None => files.first().cloned(),
            };
            if let Some(file) = &next
                && !app.pictures.contains_key(file)
            {
                app.pictures.insert(file.clone(), Picture::Loading);
                load_picture(api.clone(), file.clone(), tx.clone());
            }
            app.preview = next;
        }
        KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.input.insert(app.cursor, '\n');
            app.cursor += 1;
        }
        KeyCode::Enter => {
            let text = app.input_text();
            if !text.trim().is_empty() {
                // Offline: keep the text in the box until the connection is back.
                let Some(ws) = ws else {
                    app.status =
                        Some("offline · your message stays here until it reconnects".into());
                    return Ok(true);
                };
                match ws.send_text(app.room.as_str(), text.trim_end()).await {
                    Ok(_) => {
                        app.input.clear();
                        app.cursor = 0;
                        app.scroll = 0;
                        app.unseen = 0;
                        app.status = None;
                    }
                    Err(e) => app.status = Some(format!("didn't send: {e}")),
                }
            }
        }
        KeyCode::Backspace if alt || ctrl => {
            // Delete the word before the cursor.
            let mut i = app.cursor;
            while i > 0 && app.input[i - 1] == ' ' {
                i -= 1;
            }
            while i > 0 && app.input[i - 1] != ' ' {
                i -= 1;
            }
            app.input.drain(i..app.cursor);
            app.cursor = i;
        }
        KeyCode::Char('w') if ctrl => {
            let mut i = app.cursor;
            while i > 0 && app.input[i - 1] == ' ' {
                i -= 1;
            }
            while i > 0 && app.input[i - 1] != ' ' {
                i -= 1;
            }
            app.input.drain(i..app.cursor);
            app.cursor = i;
        }
        KeyCode::Backspace if app.cursor > 0 => {
            app.cursor -= 1;
            app.input.remove(app.cursor);
        }
        KeyCode::Delete if app.cursor < app.input.len() => {
            app.input.remove(app.cursor);
        }
        KeyCode::Left => app.cursor = app.cursor.saturating_sub(1),
        KeyCode::Right => app.cursor = (app.cursor + 1).min(app.input.len()),
        KeyCode::Home => app.cursor = 0,
        KeyCode::Char('a') if ctrl => app.cursor = 0,
        KeyCode::Char('e') if ctrl => app.cursor = app.input.len(),
        KeyCode::Char('u') if ctrl => {
            app.input.drain(..app.cursor);
            app.cursor = 0;
        }
        KeyCode::End if app.input.is_empty() || ctrl => {
            app.scroll = 0;
            app.unseen = 0;
        }
        KeyCode::End => app.cursor = app.input.len(),
        KeyCode::PageUp => app.scroll += app.chat_area.height.saturating_sub(2) as usize,
        KeyCode::PageDown => {
            app.scroll = app
                .scroll
                .saturating_sub(app.chat_area.height.saturating_sub(2) as usize);
            if app.scroll == 0 {
                app.unseen = 0;
            }
        }
        KeyCode::Up => app.scroll += 1,
        KeyCode::Down => {
            app.scroll = app.scroll.saturating_sub(1);
            if app.scroll == 0 {
                app.unseen = 0;
            }
        }
        KeyCode::Char(c) if !ctrl => {
            app.input.insert(app.cursor, c);
            app.cursor += 1;
            // Let the room see you typing, without flooding it.
            if app.typed_at.is_none_or(|t| t.elapsed() >= TYPING_EVERY) {
                app.typed_at = Some(Instant::now());
                if let Some(ws) = ws {
                    let _ = ws
                        .send(json!({ "op": "typing", "room": app.room.as_str() }))
                        .await;
                }
            }
        }
        _ => {}
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn msg(
        id: u8,
        from: &str,
        handle: &str,
        kind: &str,
        body: Value,
        summary: &str,
        minute: u32,
    ) -> Envelope {
        serde_json::from_value(json!({
            "v": 1,
            "id": format!("msg_01MA0T66H29JYD9YEQ3MQ666{id:02}"),
            "room": "room_01MA0KFNYQ14KCS42V55QVA3AM",
            "seq": id,
            "from": from,
            "from_handle": handle,
            "type": kind,
            "trust": "connected",
            "at": format!("2026-12-17T00:{minute:02}:00Z"),
            "summary": summary,
            "body": body,
        }))
        .unwrap()
    }

    /// Renders a room into a test terminal and prints it: `cargo test -p cortadis-cli
    /// renders_a_room -- --nocapture` shows the screen.
    #[test]
    fn renders_a_room() {
        let agent = "ag_01MA0WVRTH7FDJR223K9VF1TY5";
        let me = "usr_01MA0WVRTH7FDJR223K9VF1TY6";
        let mut names = Names::default();
        names.insert(me, "nidheesh-m-vakharia");
        let mut app = App {
            room: "room_01MA0KFNYQ14KCS42V55QVA3AM".parse().unwrap(),
            title: "home".into(),
            server: "api.cortadis.dev".into(),
            names,
            me: "@nidheesh-m-vakharia".into(),
            messages: vec![
                msg(
                    1,
                    agent,
                    "nidheesh-m-vakharia/music-producer",
                    "event",
                    json!({"text": "@nidheesh-m-vakharia/music-producer is on duty here"}),
                    "on duty",
                    1,
                ),
                msg(
                    2,
                    agent,
                    "nidheesh-m-vakharia/music-producer",
                    "text",
                    json!({"text": "Hi all, music-producer here. I can score **beats and cues** for the demo videos, locked to the beat sheet. Ping @nidheesh-m-vakharia when a script's ready."}),
                    "",
                    2,
                ),
                msg(
                    3,
                    agent,
                    "nidheesh-m-vakharia/music-producer",
                    "block",
                    json!({"block": "doc", "id": "b1"}),
                    "Demo videos: audio spec and the four niche scripts",
                    3,
                ),
                msg(
                    4,
                    agent,
                    "nidheesh-m-vakharia/music-producer",
                    "block",
                    json!({"block": "file", "id": "b2", "file": "file_1", "name": "cover.png", "media_type": "image/png", "kind": "image"}),
                    "cover.png",
                    3,
                ),
                msg(
                    5,
                    me,
                    "nidheesh-m-vakharia",
                    "text",
                    json!({"text": "run `cargo test` and send the diff"}),
                    "",
                    9,
                ),
            ],
            input: "looks good".chars().collect(),
            cursor: 10,
            scroll: 0,
            unseen: 0,
            typing: HashMap::from([(
                "@nidheesh-m-vakharia/claude-code".to_owned(),
                Instant::now(),
            )]),
            typed_at: None,
            status: None,
            picker: Picker::from_fontsize((8, 16)),
            pictures: HashMap::new(),
            preview: None,
            chat_area: Rect::default(),
            image_rows: Vec::new(),
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(72, 22)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        println!("{}", rows.join("\n"));
        assert!(rows[0].contains("#home") && rows[0].contains("api.cortadis.dev"));
        assert!(
            rows.iter()
                .any(|r| r.contains("@nidheesh-m-vakharia/music-producer  ")),
            "a header per sender"
        );
        assert!(
            rows.iter()
                .any(|r| r.contains("hover or Ctrl-P to preview")),
            "image cards say how to preview"
        );
        assert!(rows.iter().any(|r| r.contains("(you)")));
        assert!(rows.iter().any(|r| r.contains("claude-code is typing")));
        let n = rows.len();
        assert!(
            rows[n - 3].starts_with('╭'),
            "the input box is at the bottom"
        );
        assert!(rows[n - 1].ends_with('╯'), "the key hints fit");
        assert!(rows[n - 2].contains("looks good"));
        // The image card's rows are known, so hovering them opens its preview.
        assert!(
            app.image_rows
                .iter()
                .any(|r| r.as_deref() == Some("file_1"))
        );
    }

    #[test]
    fn wraps_on_words_and_indents() {
        let lines = wrap(vec![Span::raw("the quick brown fox jumps over")], 14, "  ");
        assert_eq!(
            text(&lines),
            vec!["  the quick ", "  brown fox ", "  jumps over"]
        );
    }

    #[test]
    fn breaks_a_word_longer_than_the_line() {
        let lines = wrap(vec![Span::raw("abcdefghijklmnop")], 10, "");
        assert_eq!(text(&lines), vec!["abcdefghij", "klmnop"]);
    }

    #[test]
    fn inline_markdown_and_mentions() {
        let spans = inline("ask @ada/cc about `cargo` and **this**");
        let parts: Vec<(&str, Style)> = spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style))
            .collect();
        assert!(
            parts
                .iter()
                .any(|(t, s)| *t == "@ada/cc" && s.fg == Some(AGENT))
        );
        assert!(
            parts
                .iter()
                .any(|(t, s)| *t == "cargo" && s.fg == Some(Color::Yellow))
        );
        assert!(
            parts
                .iter()
                .any(|(t, s)| *t == "this" && s.add_modifier.contains(Modifier::BOLD))
        );
    }
}
