use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tui_input::{Input, backend::crossterm::EventHandler};

#[derive(Default)]
pub struct Editor {
    pub input: Input,
    history: Vec<String>,
    browsing: Option<(usize, Input)>,
}

pub enum Action {
    Edit,
    Submit(String),
    Interrupt,
}

impl Editor {
    pub fn sent(&mut self, text: &str) {
        self.history.push(text.into());
        self.browsing = None;
    }

    pub fn clear_draft(&mut self) {
        self.input.reset();
    }

    pub fn key(&mut self, key: KeyEvent, closed: bool) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::Edit;
        }
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Interrupt;
            }
            _ if closed => return Action::Edit,
            KeyCode::Char('d')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && self.input.value().is_empty() =>
            {
                return Action::Submit("/quit".into());
            }
            KeyCode::Enter => return Action::Submit(self.input.value().to_owned()),
            KeyCode::Up if !self.history.is_empty() => {
                let (pos, _) = self
                    .browsing
                    .get_or_insert_with(|| (self.history.len(), self.input.clone()));
                *pos = pos.saturating_sub(1);
                self.input = Input::new(self.history[*pos].clone());
            }
            KeyCode::Down => {
                if let Some((pos, draft)) = self.browsing.take() {
                    if pos + 1 == self.history.len() {
                        self.input = draft;
                    } else {
                        self.input = Input::new(self.history[pos + 1].clone());
                        self.browsing = Some((pos + 1, draft));
                    }
                }
            }
            _ => {
                self.input.handle_event(&Event::Key(key));
            }
        }
        Action::Edit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyCode::*;

    #[test]
    fn history_restores_chinese_draft_and_cursor() {
        let mut e = Editor::default();
        e.sent("一");
        e.sent("二");
        let mut press = |code| e.key(KeyEvent::new(code, KeyModifiers::NONE), false);
        for code in [Char('查'), Char('日'), Char('志'), Left, Left, Up, Up, Up] {
            press(code);
        }
        assert!(matches!(press(Enter), Action::Submit(s) if s=="一"));
        for code in [Down, Down, Down, Char('今'), Char('天'), Right] {
            press(code);
        }
        assert!(matches!(press(Enter), Action::Submit(s) if s=="查今天日志"));
        assert_eq!(e.input.visual_cursor(), 8);
    }
}
