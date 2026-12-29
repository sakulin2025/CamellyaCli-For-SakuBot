mod input;
mod render;
mod state;

use crossterm::{
    cursor, execute,
    terminal::{self, Clear, ClearType},
};
pub use input::Action;
use ratatui::{TerminalOptions, Viewport, prelude::*};
use std::io::{self, Stdout};

type Screen = Terminal<CrosstermBackend<Stdout>>;

pub struct Ui {
    screen: Screen,
    size: (u16, u16),
    cursor_row: u16,
    editor: input::Editor,
    ops: state::Operations,
    output: Vec<Line<'static>>,
    tick: usize,
}

fn screen() -> io::Result<Screen> {
    Screen::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(5),
        },
    )
}

fn erase(rows: u16) -> io::Result<()> {
    let mut out = io::stdout();
    if rows > 0 {
        execute!(out, cursor::MoveUp(rows))?;
    }
    execute!(
        out,
        cursor::MoveToColumn(0),
        Clear(ClearType::FromCursorDown),
        cursor::Show
    )
}

impl Ui {
    pub fn open() -> io::Result<Self> {
        let size = terminal::size()?;
        terminal::enable_raw_mode()?;
        let screen = screen().inspect_err(|_| {
            let _ = terminal::disable_raw_mode();
        })?;
        Ok(Self {
            screen,
            size,
            cursor_row: 0,
            editor: Default::default(),
            ops: Default::default(),
            output: vec![],
            tick: 0,
        })
    }

    pub fn is_animating(&self) -> bool {
        self.ops.labels().len() > 0
    }

    pub fn advance(&mut self) {
        self.tick = self.tick.wrapping_add(1);
    }

    pub fn key(&mut self, key: crossterm::event::KeyEvent, closed: bool) -> Action {
        self.editor.key(key, closed)
    }

    pub fn event(&mut self, event: &serde_json::Value) {
        self.ops.event(event, &mut self.output);
    }

    pub fn notice(&mut self, line: String) {
        self.output.push(
            if line.starts_with("[错误]") || line.starts_with("[失败]") {
                line.red()
            } else {
                line.yellow()
            }
            .into(),
        );
    }

    // 自动发送的首条参数消息也进入历史，但不应清空连接期间编辑的草稿。
    pub fn clear_draft(&mut self) {
        self.editor.clear_draft();
    }

    pub fn sent(&mut self, prompt: String, line: &str) {
        self.output.push(Line::from(vec![
            prompt.cyan().bold(),
            line.to_owned().into(),
        ]));
        self.editor.sent(line);
    }

    pub fn message(&mut self, prefix: &str, text: &str) {
        self.output.push(Line::from(vec![
            prefix.to_owned().green().bold(),
            text.strip_suffix('\n').unwrap_or(text).to_owned().into(),
        ]));
    }

    fn flush_output(&mut self) -> io::Result<()> {
        for line in self.output.drain(..) {
            let rows = render::wrap(&line, self.size.0.max(1) as usize);
            for batch in rows.chunks(128) {
                self.screen.insert_before(batch.len() as u16, |buf| {
                    for (i, row) in batch.iter().enumerate() {
                        row.render(Rect::new(0, i as u16, buf.area.width, 1), buf);
                    }
                })?;
            }
        }
        Ok(())
    }

    pub fn redraw(&mut self, prompt: &str) -> io::Result<()> {
        let size = terminal::size()?;
        if size != self.size {
            // Ratatui 0.30 缩窄窗口时会清屏。只从编辑行向上定位，重建内联区域。
            erase(self.cursor_row)?;
            self.cursor_row = 0;
            self.screen = screen()?;
            self.size = size;
        }
        self.flush_output()?;
        self.screen.draw(|frame| {
            self.cursor_row = render::draw(
                frame,
                self.ops.labels(),
                self.tick,
                prompt,
                &self.editor.input,
            );
        })?;
        Ok(())
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        self.ops.unconfirmed(None, &mut self.output);
        let _ = self.flush_output();
        // 插入历史后光标可能仍停在消息行，只清理动态区域。
        let origin = self.screen.current_buffer_mut().area.y;
        let _ = execute!(
            io::stdout(),
            cursor::MoveTo(0, origin),
            Clear(ClearType::FromCursorDown),
            cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}
