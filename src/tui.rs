use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use clap::ValueEnum;
use crossterm::{
    ExecutableCommand, SynchronizedUpdate,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags},
    terminal::disable_raw_mode,
};
use ratatui::{
    DefaultTerminal, TerminalOptions, Viewport,
    layout::{Constraint, Layout},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::{
    cmd::{OpenCodeReasoning, OpenRouterModel, OpenRouterReasoning},
    printer::Mode,
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub const CMD_MODEL: &str = "/model";
pub const CMD_MODEL_ALIAS: &str = "/m";
pub const CMD_REASONING: &str = "/reasoning";
pub const CMD_REASONING_ALIAS: &str = "/r";
pub const CMD_NEW: &str = "/new";
pub const CMD_COMPACT: &str = "/compact";
pub const CMD_SHOW_REASONING: &str = "/show-reasoning";
pub const CMD_SHOW_REASONING_ALIAS: &str = "/sr";
pub const CMD_SHOW_TOOL_OUTPUT: &str = "/show-tool-output";
pub const CMD_SHOW_TOOL_OUTPUT_ALIAS: &str = "/sto";
pub const CMD_UNMERGE_TOOLS: &str = "/unmerge-tools";
pub const CMD_UNMERGE_TOOLS_ALIAS: &str = "/unmt";
pub const CMD_FS_CHANGES_SHORT: &str = "/fs-changes-short";
pub const CMD_FS_CHANGES_FULL: &str = "/fs-changes-full";

pub struct Tui {
    pub terminal: Option<DefaultTerminal>,
    pub prompt: String,
    pub images: Vec<String>,
    pub image_menu: Option<String>,
    pub queue_open: bool,
    pub queue_input: String,
    pub queued: VecDeque<QueuedPrompt>,
    pub queue_paused: bool,
    pub steer: VecDeque<String>,
    pub query_started: Option<Instant>,
    pub query_tokens: u64,
    pub query_chars: u64,
    pub generation_time: Duration,
    pub tool_time: Duration,
    pub wait_time: Duration,
    pub generation_started: Option<Instant>,
    pub status: String,
    pub accepting_input: bool,
    pub activity: Option<&'static str>,
    pub commands: Vec<(String, String)>,
    pub model_switching: bool,
    pub opencode: bool,
    pub unmerge_tools: bool,
    pub last_tool_call: Option<(String, String)>,
    pub command_selection: usize,
    pub commands_dismissed: bool,
    started: Instant,
    last_draw: Instant,
    buffer: String,
    tool_calls: Option<ToolCalls>,
    mode: Mode,
    style: Style,
    code_delimiter: usize,
}

struct ToolCalls {
    counts: BTreeMap<String, usize>,
    summary: Line<'static>,
}

struct TuiLayout {
    input: Vec<Line<'static>>,
    dynamic: Vec<Line<'static>>,
    menu: Vec<Line<'static>>,
    status_lines: Vec<Line<'static>>,
    menu_height: usize,
    height: u16,
}

pub enum TuiKey {
    Continue,
    Interrupt,
}

pub struct QueuedPrompt {
    pub text: String,
    pub images: Vec<String>,
    pub literal: bool,
}

impl QueuedPrompt {
    pub fn new(text: String, images: Vec<String>) -> Self {
        Self {
            text,
            images,
            literal: false,
        }
    }

    pub fn literal(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
            literal: true,
        }
    }
}

pub fn format_tps(tokens: u64, elapsed: Duration) -> String {
    format!(
        "{:.1} t/s",
        tokens as f64 / elapsed.as_secs_f64().max(0.001)
    )
}

pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    let (hours, minutes, seconds) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else if secs < 2 {
        format!("{:.2}s", elapsed.as_secs_f64())
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    }
}

const COLOR_BACKTICK: Color = Color::Rgb(255, 165, 0);

fn wrap_styled(chars: impl IntoIterator<Item = (char, Style)>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut buffer = Vec::new();
    let mut used = 0;

    for (c, style) in chars {
        if c.is_control() && c != '\t' {
            continue;
        }
        let text = if c == '\t' {
            " ".repeat(8 - used % 8)
        } else {
            c.to_string()
        };

        for c in text.chars() {
            let size = Span::raw(c.to_string()).width();
            if used + size > width && !buffer.is_empty() {
                lines.push(Line::from(std::mem::take(&mut buffer)));
                used = 0;
            }
            buffer.push(Span::styled(c.to_string(), style));
            used += size;
        }
    }
    lines.push(Line::from(buffer));
    lines
}

fn wrap_lines(
    text: &str,
    width: u16,
    style: Style,
    code_delimiter: Option<&mut usize>,
) -> Vec<Line<'static>> {
    let highlight = code_delimiter.is_some();
    let mut delimiter = code_delimiter.as_deref().copied().unwrap_or(0);
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if highlight {
            let trimmed = line.trim_start();
            let count = trimmed.chars().take_while(|&c| c == '`').count();
            if count >= 3 && (delimiter == 0 || delimiter == count) {
                delimiter = if delimiter == 0 { count } else { 0 };
                continue;
            }
        }
        let mut chars = Vec::new();
        let mut ticks_left = 0;
        let mut emphasized = false;
        let mut indices = line.char_indices().peekable();
        while let Some((index, c)) = indices.next() {
            let mut char_style = style;
            if highlight {
                if c == '`' && delimiter < 3 {
                    if ticks_left == 0 {
                        let count = line[index..].chars().take_while(|&c| c == '`').count();
                        if delimiter == 0 || delimiter == count {
                            ticks_left = count;
                            delimiter = if delimiter == 0 { count } else { 0 };
                        }
                    }
                    if ticks_left > 0 {
                        ticks_left -= 1;
                        continue;
                    }
                    if delimiter != 0 {
                        char_style = style.fg(COLOR_BACKTICK);
                    }
                } else if c == '*' && delimiter == 0 && line[index..].starts_with("**") {
                    emphasized = !emphasized;
                    indices.next();
                    continue;
                } else if delimiter != 0 {
                    char_style = style.fg(COLOR_BACKTICK);
                } else if emphasized {
                    char_style = style.fg(Color::Magenta);
                }
            }
            chars.push((c, char_style));
        }
        lines.extend(wrap_styled(chars, width));
    }
    if let Some(code_delimiter) = code_delimiter {
        *code_delimiter = delimiter;
    }
    lines
}

impl Tui {
    pub fn generation_elapsed(&self) -> Duration {
        self.generation_time
            + self
                .generation_started
                .map_or(Duration::ZERO, |started| started.elapsed())
    }

    pub fn new(status: String, interactive: bool) -> anyhow::Result<Self> {
        let terminal = if interactive {
            let terminal = ratatui::try_init_with_options(TerminalOptions {
                viewport: Viewport::Inline(3),
            })?;
            io::stdout().execute(event::PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
            ))?;
            io::stdout().execute(event::EnableBracketedPaste)?;
            Some(terminal)
        } else {
            None
        };
        Ok(Self {
            terminal,
            prompt: String::new(),
            images: Vec::new(),
            image_menu: None,
            queue_open: false,
            queue_input: String::new(),
            queued: VecDeque::new(),
            queue_paused: false,
            steer: VecDeque::new(),
            query_started: None,
            query_tokens: 0,
            query_chars: 0,
            generation_time: Duration::ZERO,
            tool_time: Duration::ZERO,
            wait_time: Duration::ZERO,
            generation_started: None,
            status,
            accepting_input: false,
            activity: None,
            commands: [
                (CMD_MODEL, "Change model (/m)"),
                (CMD_REASONING, "Change reasoning level (/r)"),
                (CMD_NEW, "Start a new session"),
                (CMD_COMPACT, "Compact conversation context"),
                (CMD_SHOW_REASONING, "Toggle reasoning output (/sr)"),
                (CMD_SHOW_TOOL_OUTPUT, "Toggle tool output (/sto)"),
                (CMD_UNMERGE_TOOLS, "Toggle separate tool calls (/unmt)"),
                (CMD_FS_CHANGES_SHORT, "List changed files as a tree"),
                (CMD_FS_CHANGES_FULL, "List changed files with diffs"),
            ]
            .into_iter()
            .map(|(name, description)| (name.to_owned(), description.to_owned()))
            .collect(),
            model_switching: false,
            opencode: false,
            unmerge_tools: false,
            last_tool_call: None,
            command_selection: 0,
            commands_dismissed: false,
            started: Instant::now(),
            last_draw: Instant::now(),
            buffer: String::new(),
            tool_calls: None,
            mode: Mode::None,
            style: Style::default(),
            code_delimiter: 0,
        })
    }

    pub fn command_matches(&self) -> Vec<(&str, &str)> {
        if !self.accepting_input
            || self.image_menu.is_some()
            || self.queue_open
            || self.commands_dismissed
            || !self.prompt.starts_with('/')
        {
            return Vec::new();
        }
        if let Some((command, arg)) = self.prompt.split_once(char::is_whitespace) {
            let arg = arg.trim_start();
            if arg.contains(char::is_whitespace) {
                return Vec::new();
            }
            let prefix = arg.to_ascii_lowercase();
            return match command {
                CMD_MODEL | CMD_MODEL_ALIAS if self.model_switching => {
                    OpenRouterModel::value_variants()
                        .iter()
                        .filter(|model| !matches!(model, OpenRouterModel::None))
                        .filter(|model| model.as_str().starts_with(&prefix))
                        .map(|model| (model.as_str(), model.model()))
                        .collect()
                }
                CMD_REASONING | CMD_REASONING_ALIAS if self.opencode => {
                    OpenCodeReasoning::value_variants()
                        .iter()
                        .map(OpenCodeReasoning::as_str)
                        .filter(|name| name.starts_with(&prefix))
                        .map(|name| (name, ""))
                        .collect()
                }
                CMD_REASONING | CMD_REASONING_ALIAS => OpenRouterReasoning::value_variants()
                    .iter()
                    .map(OpenRouterReasoning::as_str)
                    .filter(|name| name.starts_with(&prefix))
                    .map(|name| (name, ""))
                    .collect(),
                _ => Vec::new(),
            };
        }
        self.commands
            .iter()
            .filter(|(name, _)| name.starts_with(&self.prompt))
            .map(|(name, description)| (name.as_str(), description.as_str()))
            .collect()
    }

    pub fn draw(&mut self) -> anyhow::Result<()> {
        if self.terminal.is_none() {
            return Ok(());
        }
        self.prepare_terminal()?;
        io::stdout().sync_update(|_| self.draw_inner())?
    }

    fn prepare_terminal(&mut self) -> anyhow::Result<()> {
        let (size, area) = {
            let terminal = self.terminal.as_mut().unwrap();
            terminal.autoresize()?;
            (terminal.size()?, terminal.get_frame().area())
        };
        let height = self.layout(size.width, size.height).height;
        if area.height != height {
            let terminal = self.terminal.as_mut().unwrap();
            terminal.clear()?;
            terminal.set_cursor_position((area.x, area.y))?;
            *terminal = DefaultTerminal::with_options(
                ratatui::backend::CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Inline(height),
                },
            )?;
        }
        Ok(())
    }

    fn layout(&self, width: u16, height: u16) -> TuiLayout {
        let text = if self.queue_open {
            self.queue_menu_text()
        } else if let Some(menu) = &self.image_menu {
            menu.clone()
        } else if self.accepting_input || !self.prompt.is_empty() {
            if self.images.is_empty() {
                format!("> {}", self.prompt)
            } else {
                format!("[{} image(s)] > {}", self.images.len(), self.prompt)
            }
        } else if let Some(activity) = self.activity {
            let spinner =
                SPINNER[(self.started.elapsed().as_millis() / 50) as usize % SPINNER.len()];
            format!("{spinner} {activity}")
        } else {
            String::new()
        };
        let style = if self.accepting_input || self.queue_open {
            Style::default()
        } else {
            Style::default().fg(Color::Rgb(255, 165, 0))
        };
        let input = wrap_lines(&text, width, style, None);
        let mut code_delimiter = self.code_delimiter;
        let dynamic = if let Some(calls) = &self.tool_calls {
            vec![calls.summary.clone()]
        } else {
            wrap_lines(
                &self.buffer,
                width,
                self.style,
                (self.mode == Mode::Content).then_some(&mut code_delimiter),
            )
        };
        let status = match self.query_started {
            Some(started) => {
                let tokens = self.query_tokens + self.query_chars / 3;
                format!(
                    "{} | {} | {}",
                    format_elapsed(started.elapsed()),
                    format_tps(tokens, self.generation_elapsed()),
                    self.status
                )
            }
            None => format!("0.0 t/s | {}", self.status),
        };
        let mut status_lines = vec![Line::styled(status, Style::default().fg(Color::Green))];
        let mut queue_info = String::new();
        if !self.queued.is_empty() {
            let paused = if self.queue_paused { " (paused)" } else { "" };
            queue_info.push_str(&format!("queued {}{paused}", self.queued.len()));
        }
        if !self.steer.is_empty() {
            if !queue_info.is_empty() {
                queue_info.push_str(" | ");
            }
            queue_info.push_str(&format!("steer {}", self.steer.len()));
        }
        if let Some(first) = self.queued.front() {
            let preview: String = first.text.replace('\n', " ").chars().take(24).collect();
            queue_info.push_str(&format!(" | queued: {preview}"));
        }
        if let Some(first) = self.steer.front() {
            let preview: String = first.replace('\n', " ").chars().take(24).collect();
            queue_info.push_str(&format!(" | steer: {preview}"));
        }
        if !queue_info.is_empty() {
            status_lines.push(Line::styled(queue_info, Style::default().fg(Color::Green)));
        }
        let status_height = status_lines.len();
        let matches = self.command_matches();
        let available_height = usize::from(height);
        let available_height =
            available_height - (input.len() + status_height + 1).min(available_height);
        let menu_height = if self.accepting_input && self.image_menu.is_none() && !self.queue_open {
            self.commands
                .len()
                .max(matches.len())
                .min(6)
                .min(available_height)
        } else {
            0
        };
        let start = self.command_selection + 1;
        let start = start - menu_height.min(start);
        let menu: Vec<Line<'static>> = matches
            .iter()
            .enumerate()
            .skip(start)
            .take(menu_height)
            .map(|(index, (name, description))| {
                let selected = index == self.command_selection;
                Line::styled(
                    format!(
                        "{} {name}  {}",
                        if selected { ">" } else { " " },
                        description
                    ),
                    if selected {
                        Style::default().fg(Color::Black).bg(Color::Cyan)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    },
                )
            })
            .collect();
        let height = (dynamic.len() + input.len() + menu_height + status_height)
            .min(usize::from(height)) as u16;
        TuiLayout {
            input,
            dynamic,
            menu,
            status_lines,
            menu_height,
            height,
        }
    }

    fn draw_inner(&mut self) -> anyhow::Result<()> {
        let size = self.terminal.as_ref().unwrap().size()?;
        let layout = self.layout(size.width, size.height);
        let show_input = (self.accepting_input || !self.prompt.is_empty())
            && self.image_menu.is_none()
            && !self.queue_open;
        let terminal = self.terminal.as_mut().unwrap();
        terminal.draw(|frame| {
            let [content, prompt, dropdown, status] = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(layout.input.len().min(usize::from(u16::MAX)) as u16),
                Constraint::Length(layout.menu_height as u16),
                Constraint::Length(layout.status_lines.len() as u16),
            ])
            .areas(frame.area());
            let offset =
                layout.dynamic.len() - usize::from(content.height).min(layout.dynamic.len());
            frame.render_widget(Paragraph::new(layout.dynamic[offset..].to_vec()), content);
            let offset = layout.input.len() - usize::from(prompt.height).min(layout.input.len());
            if show_input && prompt.width > 0 && prompt.height > 0 {
                let x = layout
                    .input
                    .last()
                    .map_or(0, Line::width)
                    .min(usize::from(prompt.width - 1));
                let y = (layout.input.len() - offset - 1) as u16;
                frame.set_cursor_position((prompt.x + x as u16, prompt.y + y));
            }
            frame.render_widget(Paragraph::new(layout.input[offset..].to_vec()), prompt);
            frame.render_widget(Paragraph::new(layout.menu), dropdown);
            frame.render_widget(Paragraph::new(layout.status_lines), status);
        })?;
        self.last_draw = Instant::now();
        Ok(())
    }

    fn queue_menu_text(&self) -> String {
        let list = self
            .queued
            .iter()
            .enumerate()
            .map(|(index, message)| format!("{}: {}", index + 1, message.text.replace('\n', " ")))
            .collect::<Vec<_>>()
            .join("\n");
        let list = if list.is_empty() { "empty" } else { &list };
        format!(
            "Queued:\n{list}\n> {}\nEnter: queue | Backspace: remove last | Esc: chat",
            self.queue_input
        )
    }

    pub fn key(&mut self, key: KeyEvent) -> anyhow::Result<TuiKey> {
        if self.queue_open {
            return self.queue_menu_key(key);
        }
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(TuiKey::Interrupt);
            }
            (KeyCode::Char('q'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                if self.prompt.is_empty() {
                    self.queue_open = true;
                } else {
                    self.queue_prompt(false);
                }
            }
            (KeyCode::Char('t'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                if self.prompt.is_empty() {
                } else if self.query_started.is_some() {
                    self.steer.push_back(std::mem::take(&mut self.prompt));
                } else {
                    self.queue_prompt(true);
                }
            }
            (KeyCode::Char('u'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_unmerge_tools()?;
            }
            (KeyCode::Enter, modifiers) if modifiers.contains(KeyModifiers::SHIFT) => {
                self.prompt.push('\n');
            }
            (KeyCode::Enter, _) if self.prompt.is_empty() => {
                if !self.images.is_empty() {
                    let images = std::mem::take(&mut self.images);
                    self.queued
                        .push_back(QueuedPrompt::new(String::new(), images));
                    self.queue_paused = false;
                } else if self.queue_paused && !self.queued.is_empty() {
                    self.queue_paused = false;
                }
            }
            (KeyCode::Enter, _) => {
                self.queue_prompt(false);
            }
            (KeyCode::Backspace, _) => {
                self.prompt.pop();
            }
            (KeyCode::Char(c), modifiers)
                if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT =>
            {
                self.prompt.push(c);
            }
            _ => {}
        }
        self.draw()?;
        Ok(TuiKey::Continue)
    }

    fn queue_prompt(&mut self, literal: bool) {
        let text = std::mem::take(&mut self.prompt);
        let images = std::mem::take(&mut self.images);
        let entry = QueuedPrompt {
            text,
            images,
            literal,
        };
        if literal {
            let index = self
                .queued
                .iter()
                .take_while(|queued| queued.literal)
                .count();
            self.queued.insert(index, entry);
        } else {
            self.queued.push_back(entry);
        }
        self.queue_paused = false;
    }

    fn queue_menu_key(&mut self, key: KeyEvent) -> anyhow::Result<TuiKey> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.queue_open = false;
                self.queue_paused = true;
                return Ok(TuiKey::Interrupt);
            }
            (KeyCode::Esc, _) => {
                self.queue_open = false;
                self.queue_input.clear();
            }
            (KeyCode::Char('q'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.queue_open = false;
                self.queue_input.clear();
            }
            (KeyCode::Enter, _) => {
                if !self.queue_input.is_empty() {
                    let text = std::mem::take(&mut self.queue_input);
                    self.queued.push_back(QueuedPrompt::new(text, Vec::new()));
                    self.queue_paused = false;
                }
            }
            (KeyCode::Backspace, _) => {
                if self.queue_input.pop().is_none() {
                    self.queued.pop_back();
                }
            }
            (KeyCode::Char(c), modifiers)
                if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT =>
            {
                self.queue_input.push(c);
            }
            _ => {}
        }
        self.draw()?;
        Ok(TuiKey::Continue)
    }

    pub fn recv<T>(&mut self, rx: &Receiver<T>) -> anyhow::Result<Option<T>> {
        if self.terminal.is_none() {
            return Ok(rx.recv().ok());
        }
        let frame = Duration::from_millis(50);
        loop {
            if let TuiKey::Interrupt = self.poll_keys()? {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            if self.last_draw.elapsed() >= frame {
                self.draw()?;
            }
            let timeout = frame
                .checked_sub(self.last_draw.elapsed())
                .unwrap_or(Duration::ZERO);
            match rx.recv_timeout(timeout) {
                Ok(value) => return Ok(Some(value)),
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub fn poll(&mut self) -> anyhow::Result<TuiKey> {
        if self.terminal.is_none() {
            return Ok(TuiKey::Continue);
        }
        self.poll_keys()
    }

    fn poll_keys(&mut self) -> anyhow::Result<TuiKey> {
        loop {
            if !event::poll(Duration::ZERO)? {
                break;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let TuiKey::Interrupt = self.key(key)? {
                        return Ok(TuiKey::Interrupt);
                    }
                }
                Event::Paste(text) => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    if self.queue_open {
                        self.queue_input.push_str(&text);
                    } else {
                        self.prompt.push_str(&text);
                    }
                    self.draw()?;
                }
                _ => {}
            }
        }
        Ok(TuiKey::Continue)
    }

    pub fn run<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        self.draw()?;
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        thread::spawn(move || {
            let _ = tx.send(work(worker_cancelled));
        });
        let result = self.recv(&rx);
        cancelled.store(true, Ordering::Relaxed);
        self.last_tool_call = None;
        result?.ok_or_else(|| anyhow::anyhow!("worker disconnected"))
    }

    pub fn write(&mut self, text: &str) -> anyhow::Result<()> {
        if self.terminal.is_none() {
            return Ok(());
        }
        let width = {
            let terminal = self.terminal.as_mut().unwrap();
            terminal.autoresize()?;
            terminal.size()?.width
        };
        let calls = self.tool_calls.take();
        let mut completed = Vec::new();
        for part in text.split_inclusive('\n') {
            if let Some(line) = part.strip_suffix('\n') {
                self.buffer.push_str(line);
                let lines = wrap_lines(
                    &self.buffer,
                    width,
                    self.style,
                    (self.mode == Mode::Content).then_some(&mut self.code_delimiter),
                );
                completed.push(lines);
                self.buffer.clear();
            } else {
                self.buffer.push_str(part);
            }
        }
        self.render_lines(calls, completed)
    }

    pub fn write_lines(&mut self, lines: Vec<Line<'static>>) -> anyhow::Result<()> {
        if self.terminal.is_none() {
            return Ok(());
        }
        self.finish()?;
        let width = {
            let terminal = self.terminal.as_mut().unwrap();
            terminal.autoresize()?;
            terminal.size()?.width
        };
        let calls = self.tool_calls.take();
        let completed = lines
            .into_iter()
            .map(|line| {
                wrap_styled(
                    line.spans.into_iter().flat_map(|span| {
                        let style = span.style;
                        span.content
                            .chars()
                            .map(move |c| (c, style))
                            .collect::<Vec<_>>()
                    }),
                    width,
                )
            })
            .collect::<Vec<_>>();
        self.render_lines(calls, completed)
    }

    fn render_lines(
        &mut self,
        calls: Option<ToolCalls>,
        completed: Vec<Vec<Line<'static>>>,
    ) -> anyhow::Result<()> {
        self.prepare_terminal()?;
        io::stdout().sync_update(|_| {
            let terminal = self.terminal.as_mut().unwrap();
            if let Some(calls) = calls {
                terminal.insert_before(1, |buf| calls.summary.render(buf.area, buf))?;
            }
            for lines in completed {
                for chunk in lines.chunks(usize::from(u16::MAX)) {
                    terminal.insert_before(chunk.len() as u16, |buf| {
                        Paragraph::new(chunk.to_vec()).render(buf.area, buf);
                    })?;
                }
            }
            self.draw_inner()
        })?
    }

    pub fn write_faint(&mut self, text: &str) -> anyhow::Result<()> {
        self.finish()?;
        self.style = Style::default().fg(Color::Rgb(130, 130, 130));
        let result = self.write(text).and_then(|()| self.flush());
        self.style = Style::default();
        result
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        if !self.buffer.is_empty() {
            self.write("\n")?;
        }
        Ok(())
    }

    pub fn print(&mut self, mode: Mode, text: &str) -> anyhow::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if mode != self.mode {
            self.flush()?;
            self.style = if mode == Mode::Reasoning {
                Style::default().fg(Color::Rgb(130, 150, 170))
            } else {
                Style::default()
            };
            self.code_delimiter = 0;
            self.mode = mode;
        }
        self.write(text)
    }

    pub fn finish(&mut self) -> anyhow::Result<()> {
        self.flush()?;
        self.code_delimiter = 0;
        self.mode = Mode::None;
        self.style = Style::default();
        if self.tool_calls.is_some() {
            self.write("")
        } else {
            self.draw()
        }
    }

    pub fn toggle_unmerge_tools(&mut self) -> anyhow::Result<()> {
        self.unmerge_tools = !self.unmerge_tools;

        if !self.buffer.is_empty() {
            self.write("\n")?;
        }

        self.write(&format!("unmerge-tools: {}\n", self.unmerge_tools))?;

        if self.unmerge_tools
            && let Some((name, args)) = self.last_tool_call.clone()
        {
            self.tool(&name, &args)?;
        }

        Ok(())
    }

    pub fn tool_call(&mut self, name: &str, args: &str) -> anyhow::Result<()> {
        self.last_tool_call = Some((name.to_owned(), args.to_owned()));

        if self.unmerge_tools || self.terminal.is_none() {
            return self.tool(name, args);
        }

        let style = Style::default().fg(Color::Indexed(37));
        if let Some(calls) = &mut self.tool_calls {
            *calls.counts.entry(name.to_owned()).or_default() += 1;
            let summary = calls
                .counts
                .iter()
                .map(|(name, count)| format!("[{name}] {count}"))
                .collect::<Vec<_>>()
                .join(" | ");
            calls.summary = Line::styled(summary, style);
        } else {
            self.finish()?;
            let args = args.replace(['\n', '\r', '\t'], " ");
            self.tool_calls = Some(ToolCalls {
                counts: BTreeMap::from([(name.to_owned(), 1)]),
                summary: Line::styled(format!("[{name}] {args}"), style),
            });
        }
        self.draw()
    }

    pub fn tool(&mut self, name: &str, args: &str) -> anyhow::Result<()> {
        self.finish()?;
        self.style = Style::default().fg(Color::Indexed(37));
        self.write(&format!("[{name}] {args}\n"))?;
        self.style = Style::default();
        Ok(())
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.finish();
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let _ = terminal.clear();
        let _ = terminal.show_cursor();
        let _ = io::stdout().execute(event::PopKeyboardEnhancementFlags);
        let _ = io::stdout().execute(event::DisableBracketedPaste);
        let _ = disable_raw_mode();
    }
}
