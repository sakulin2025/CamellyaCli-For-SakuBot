use ratatui::prelude::*;
use tui_input::Input;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// 按字素簇换行，避免截断中文和组合字符。远端内容中的控制字符不交给终端执行。
pub fn wrap(line: &Line<'_>, width: usize) -> Vec<Line<'static>> {
    let mut rows = vec![];
    let mut row = Line::default();
    let mut used = 0;
    for span in &line.spans {
        let mut part = String::new();
        for g in span.content.graphemes(true) {
            let newline = matches!(g, "\n" | "\r\n");
            let g = if g.chars().any(char::is_control) {
                " "
            } else {
                g
            };
            let n = g.width();
            if newline || (used > 0 && used + n > width) {
                row.push_span(Span::styled(std::mem::take(&mut part), span.style));
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if !newline {
                part.push_str(g);
                used += n;
            }
        }
        row.push_span(Span::styled(part, span.style));
    }
    rows.push(row);
    rows
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TargetStatus {
    None,
    Attached,
    MissingHint,
}

fn rule(width: usize, label: Option<Span<'static>>) -> Line<'static> {
    match label {
        Some(label) => Line::from(vec![
            "── ".dark_gray(),
            label,
            " ".into(),
            "─".repeat(width).dark_gray(),
        ]),
        None => Line::from("─".repeat(width)).dark_gray(),
    }
}

pub fn draw<'a>(
    frame: &mut Frame,
    labels: impl DoubleEndedIterator<Item = &'a str> + ExactSizeIterator,
    tick: usize,
    prompt: &str,
    input: &Input,
    target: TargetStatus,
) -> u16 {
    let area = frame.area();
    let width = area.width as usize;
    if area.is_empty() {
        return 0;
    }
    let mut y = area.y;
    let reserved = if target == TargetStatus::MissingHint {
        3
    } else {
        2
    };
    let capacity = area.height.saturating_sub(reserved) as usize;
    let skip = labels.len().saturating_sub(capacity);
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][tick % 10];
    for (i, label) in labels.skip(skip).enumerate() {
        let extra = if i == 0 && skip > 0 {
            format!("+{skip} ")
        } else {
            String::new()
        };
        frame.render_widget(
            Line::from(format!("{extra}{spinner} {label}")).yellow(),
            Rect::new(0, y, area.width, 1),
        );
        y += 1;
    }
    if y + 1 < area.bottom() {
        let label = (target != TargetStatus::None).then(|| "本轮问答将额外附带对象信息".cyan());
        frame.render_widget(rule(width, label), Rect::new(0, y, area.width, 1));
        y += 1;
    }
    let prefix = if prompt.width() + 2 < width {
        prompt
    } else if width >= 4 {
        "> "
    } else {
        ""
    };
    let available = width - prefix.width();
    let scroll = input.visual_scroll(available - 1);
    let mut offset = 0;
    let mut value = input.value();
    for g in input.value().graphemes(true) {
        if offset >= scroll {
            break;
        }
        offset += g.width();
        value = &value[g.len()..];
    }
    let x = prefix.width() + input.visual_cursor().saturating_sub(offset);
    frame.render_widget(
        Line::from(vec![prefix.cyan().bold(), Span::raw(value)]),
        Rect::new(0, y, area.width, 1),
    );
    frame.set_cursor_position((x.min(width - 1) as u16, y));
    if y + 1 < area.bottom() {
        let warning =
            (target == TargetStatus::MissingHint).then(|| "Agent 可能无法访问到目标对象".yellow());
        frame.render_widget(rule(width, warning), Rect::new(0, y + 1, area.width, 1));
    }
    y - area.y
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::{Backend, TestBackend};
    #[test]
    fn wraps_unicode_without_splitting_clusters_or_executing_controls() {
        let line = Line::from(vec!["你> ".cyan(), "a好e\u{301}\n\n\x1b[2J".into()]);
        let rows = wrap(&line, 5);
        assert_eq!(
            rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["你> a", "好e\u{301}", "", " [2J"]
        );
        assert_eq!(rows[0].spans[0].style.fg, Some(Color::Cyan));
    }

    #[test]
    fn target_labels_follow_the_first_question_and_device_hint() {
        let mut terminal = Terminal::new(TestBackend::new(48, 3)).unwrap();
        for status in [
            TargetStatus::MissingHint,
            TargetStatus::Attached,
            TargetStatus::None,
        ] {
            terminal
                .draw(|frame| {
                    draw(
                        frame,
                        std::iter::empty(),
                        0,
                        "你> ",
                        &Input::default(),
                        status,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row = |y: u16| (0..48).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            assert_eq!(row(0).starts_with("── 本"), status != TargetStatus::None);
            assert_eq!(row(1).chars().next(), Some('你'));
            assert_eq!(
                row(2).starts_with("── Agent"),
                status == TargetStatus::MissingHint
            );
        }
    }

    #[test]
    fn narrow_view_keeps_editor_cursor_and_shows_hidden_count() {
        let mut terminal = Terminal::new(TestBackend::new(10, 4)).unwrap();
        let input = Input::new("查一下今天的日志".into());
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    ["工具1", "工具2", "工具3"].into_iter(),
                    0,
                    "你> ",
                    &input,
                    TargetStatus::None,
                );
            })
            .unwrap();
        let backend = terminal.backend_mut();
        assert_eq!(backend.get_cursor_position().unwrap(), Position::new(8, 3));
        assert_eq!(backend.buffer()[(0, 0)].symbol(), "+");
        assert_eq!(backend.buffer()[(4, 3)].symbol(), "日");
        assert_eq!(backend.buffer()[(6, 3)].symbol(), "志");
    }
}
