//! 只处理回复中的行内标记。按源文本位置保留列表、链接地址和未识别的语法。
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::prelude::*;

pub fn message(prefix: &str, text: &str) -> Line<'static> {
    let mut output = Line::from(prefix.to_owned().green().bold());
    let mut fence = None;
    for (i, line) in text.lines().enumerate() {
        if i != 0 {
            output.push_span("\n");
        }
        // 围栏中的示例代码保持原样，不能把里面的 *、~ 等当成格式。
        let trimmed = line.trim_start();
        if let Some((marker, len)) = fence {
            let rest = trimmed.trim_start_matches(marker);
            if trimmed.len() - rest.len() >= len && rest.trim().is_empty() {
                fence = None;
            }
        } else {
            if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
                let rest = trimmed.trim_start_matches(marker);
                let len = trimmed.len() - rest.len();
                if len >= 3 && !rest.contains(marker) {
                    fence = Some((marker, len));
                }
            }
            if fence.is_none() {
                inline(line, &mut output);
                continue;
            }
        }
        output.push_span(line.to_owned());
    }
    output
}

fn inline(source: &str, output: &mut Line<'static>) {
    if !source.contains(['*', '_', '~', '`', '<', '\\']) {
        output.push_span(source.to_owned());
        return;
    }
    // 前缀使以列表符、缩进或 HTML 开头的行也按行内语法解析。
    let input = format!("x {source}");
    let events: Vec<_> = Parser::new_ext(&input, Options::ENABLE_STRIKETHROUGH)
        .into_offset_iter()
        .collect();
    let mut style = Style::default();
    let mut stack = Vec::new();
    let mut pos = 2;
    // 下划线是对 Markdown 的扩展，只认成对的 <u>，不解析代码中的标签。
    let last_close = events.iter().rposition(
        |(event, _)| matches!(event, Event::InlineHtml(h) if h.eq_ignore_ascii_case("</u>")),
    );
    let mut underline = false;
    for (i, (event, range)) in events.iter().enumerate() {
        let current = if underline {
            style.light_blue().underlined()
        } else {
            style
        };
        let mut start = range.start;
        let mut end = range.end;
        let next = match event {
            Event::Start(tag @ (Tag::Strong | Tag::Emphasis | Tag::Strikethrough)) => {
                let (len, next) = match tag {
                    Tag::Strong => (2, style.yellow().bold()),
                    Tag::Emphasis => (1, style.magenta().italic()),
                    _ => (
                        if input[start..].starts_with("~~") {
                            2
                        } else {
                            1
                        },
                        style.red().crossed_out(),
                    ),
                };
                end = start + len;
                stack.push((style, len));
                next
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
                let Some((previous, len)) = stack.pop() else {
                    continue;
                };
                start = end - len;
                previous
            }
            Event::Code(_) => style,
            Event::InlineHtml(html)
                if html.eq_ignore_ascii_case("<u>")
                    && !underline
                    && last_close.is_some_and(|end| i < end) =>
            {
                underline = true;
                style
            }
            Event::InlineHtml(html) if html.eq_ignore_ascii_case("</u>") && underline => {
                underline = false;
                style
            }
            Event::Text(_)
                if start > pos
                    && input.as_bytes()[start - 1] == b'\\'
                    && input
                        .as_bytes()
                        .get(start)
                        .is_some_and(u8::is_ascii_punctuation) =>
            {
                end = start;
                start -= 1;
                style
            }
            _ => continue,
        };
        if start > pos {
            output.push_span(Span::styled(input[pos..start].to_owned(), current));
        }
        if let Event::Code(code) = event {
            output.push_span(Span::styled(code.to_string(), current.cyan()));
        }
        style = next;
        pos = end;
    }
    if pos < input.len() {
        output.push_span(input[pos..].to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_inline_styles_and_restores_plain_text() {
        let line = message(
            "助手> ",
            "**粗体** *斜体* `code` ~~删除~~ <u>下划线</u> 后文",
        );
        assert_eq!(line.to_string(), "助手> 粗体 斜体 code 删除 下划线 后文");
        for (text, color, modifier) in [
            ("粗体", Color::Yellow, Modifier::BOLD),
            ("斜体", Color::Magenta, Modifier::ITALIC),
            ("code", Color::Cyan, Modifier::empty()),
            ("删除", Color::Red, Modifier::CROSSED_OUT),
            ("下划线", Color::LightBlue, Modifier::UNDERLINED),
        ] {
            let span = line.spans.iter().find(|s| s.content == text).unwrap();
            assert_eq!(span.style.fg, Some(color));
            assert!(span.style.add_modifier.contains(modifier));
        }
        assert_eq!(line.spans.last().unwrap().style, Style::default());
    }

    #[test]
    fn nested_and_literal_markup() {
        let line = message("", "***强调*** 和 __粗体__ 与 _斜体_，``a`b **字面**``");
        assert_eq!(line.to_string(), "强调 和 粗体 与 斜体，a`b **字面**");
        assert!(line.spans.iter().any(|s| {
            s.content == "强调"
                && s.style
                    .add_modifier
                    .contains(Modifier::BOLD | Modifier::ITALIC)
        }));
    }

    #[test]
    fn keeps_blocks_addresses_and_unmatched_markers() {
        let text =
            "**分行\n结束**\n\n```rust\n**示例**\n```\n- [**文档**](https://host/a_b_c) <u>缺尾";
        assert_eq!(
            crate::terminal::render::wrap(&message("", text), 100)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
            text.replace("**文档**", "文档")
        );
        assert_eq!(
            message("", r"\*字面\* 和 foo_bar_baz").to_string(),
            "*字面* 和 foo_bar_baz"
        );
    }
}
