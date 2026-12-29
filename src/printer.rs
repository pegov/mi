#![allow(dead_code)]

use std::io::Write;

use crate::credits;

#[derive(Clone, Default, PartialEq)]
pub enum Mode {
    #[default]
    None,
    Reasoning,
    ToolCall,
    Tool,
    Content,
}

#[derive(Clone, Default)]
pub struct Printer {
    mode: Mode,
}

pub const ANSI_RESET: &str = "\x1b[0m";
pub const ANSI_RESET_FAINT: &str = "\x1b[22m";
pub const ANSI_FAINT: &str = "\x1b[2m";
pub const ANSI_BOLD: &str = "\x1b[1m";
pub const ANSI_GREEN: &str = "\x1b[32m";
pub const ANSI_RED: &str = "\x1b[31m";
pub const ANSI_BLUE: &str = "\x1b[34m";
pub const ANSI_LIGHT_BLUE: &str = "\x1b[94m";
pub const ANSI_BRIGHT_BLUE: &str = "\x1b[94m";
pub const ANSI_MAGENTA: &str = "\x1b[35m";
pub const ANSI_CYAN: &str = "\x1b[36m";
pub const ANSI_ORANGE: &str = "\x1b[38;2;255;165;0m";
pub const ANSI_BACKTICK: &str = ANSI_ORANGE;
pub const ANSI_BRIGHT_CYAN: &str = "\x1b[96m";
pub const ANSI_COLOR_24: &str = "\x1b[38;5;24m";
pub const ANSI_COLOR_30: &str = "\x1b[38;5;30m";
pub const ANSI_COLOR_37: &str = "\x1b[38;5;37m";
pub const ANSI_TOOL: &str = ANSI_COLOR_37;
pub const ANSI_HIDE_CURSOR: &str = "\x1b[?25l";
pub const ANSI_SHOW_CURSOR: &str = "\x1b[?25h";

pub struct Cursor {
    max_context: Option<u64>,
}

impl Cursor {
    pub fn new(max_context: Option<u64>) -> Self {
        Self { max_context }
    }

    pub fn to_string(&self, session: &credits::Session) -> String {
        let used_context_percentage = if let Some(max_context) = self.max_context {
            session.active_context_tokens as f64 * 100.0 / max_context as f64
        } else {
            0.0
        };

        format!(
            "{} / {} | {}({}) ↓, {} ↑, {} / {} ({:.2}%)\n> ",
            session.delta_string(),
            session.remaining_string(),
            format_tokens_count(session.input_tokens),
            format_tokens_count(session.cache_tokens),
            format_tokens_count(session.output_tokens),
            format_tokens_count(session.active_context_tokens),
            self.max_context.map_or("?".into(), format_tokens_count),
            used_context_percentage,
        )
    }
}

fn format_tokens_count(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{}m", value / 1_000_000)
    } else if value >= 1_000 {
        format!("{}k", value / 1_000)
    } else {
        value.to_string()
    }
}

impl Printer {
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub fn hide_cursor(&self) -> anyhow::Result<()> {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(ANSI_HIDE_CURSOR.as_bytes())?;
        stdout.write_all(ANSI_BOLD.as_bytes())?;
        stdout.flush()?;
        Ok(())
    }

    pub fn show_cursor(&self) -> anyhow::Result<()> {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(ANSI_SHOW_CURSOR.as_bytes())?;
        stdout.flush()?;
        Ok(())
    }

    pub fn tool(&mut self, tool_name: &str, tool_args: &str) -> anyhow::Result<()> {
        {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(ANSI_TOOL.as_bytes())?;
            writeln!(stdout, "[{}] {}", tool_name, tool_args)?;
        }
        self.reset()?;
        Ok(())
    }

    pub fn skill(&mut self, skill_name: &str) -> anyhow::Result<()> {
        self.tool("skill", skill_name)
    }

    pub fn print(&mut self, mode: Mode, content: &str) -> anyhow::Result<()> {
        let mut stdout = std::io::stdout().lock();

        match (self.mode.clone(), mode.clone()) {
            (Mode::None, Mode::Content) => {}
            (Mode::None, Mode::Reasoning) => {
                stdout.write_all("<THINK>\n".as_bytes())?;
            }
            (Mode::Content, Mode::Content) => {}
            (Mode::Content, Mode::Reasoning) => {
                stdout.write_all("\n<THINK>\n".as_bytes())?;
            }
            (Mode::Reasoning, Mode::Content) => {
                // TODO: if no new line before, i should add it here
                stdout.write_all("</THINK>\n".as_bytes())?;
            }
            (Mode::Reasoning, Mode::Reasoning) => {}
            _ => {}
        }

        self.mode = mode;
        stdout.write_all(content.as_bytes())?;
        stdout.flush()?;
        Ok(())
    }

    pub fn reset(&mut self) -> anyhow::Result<()> {
        self.mode = Mode::None;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(ANSI_RESET.as_bytes())?;
        stdout.write_all(ANSI_RESET_FAINT.as_bytes())?;
        stdout.flush()?;
        Ok(())
    }

    pub fn new_line(&mut self) -> anyhow::Result<()> {
        std::io::stdout().write_all("\n".as_bytes())?;
        Ok(())
    }
}

impl Drop for Printer {
    fn drop(&mut self) {
        let _ = self.reset();
    }
}
