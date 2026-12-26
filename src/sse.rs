//! 增量式 Server-Sent Events 解析器。
//!
//! 网络分块可能截断一行、一个 UTF-8 字符，也可能一次包含多个事件。
//! 这里按字节保留未完成的行，直到遇到完整的行结束符后再按 UTF-8 解码。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` 字段；调用方通常以 data 里的 JSON `type` 为准。
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    data: String,
    event: Option<String>,
    first_line: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            data: String::new(),
            event: None,
            first_line: true,
        }
    }

    /// 输入一段原始字节，返回其中已经完整的事件。
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut consumed = 0usize;

        while let Some((line_end, separator_len)) = find_line_end(&self.buffer[consumed..]) {
            let line = std::str::from_utf8(&self.buffer[consumed..consumed + line_end])
                .map_err(|_| "服务端返回的流不是有效的 UTF-8。".to_string())?
                .to_string();
            consumed += line_end + separator_len;
            self.process_line(&line, &mut events);
        }

        if consumed > 0 {
            self.buffer.drain(..consumed);
        }
        Ok(events)
    }

    /// 在流结束时调用：处理末尾没有换行符的残行，并派发最后一个待完成事件。
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, String> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut leftover = std::mem::take(&mut self.buffer);
            // 流末尾孤立的 CR 也视为行结束符。
            if leftover.ends_with(b"\r") {
                leftover.pop();
            }
            let line = std::str::from_utf8(&leftover)
                .map_err(|_| "服务端返回的流不是有效的 UTF-8。".to_string())?
                .to_string();
            self.process_line(&line, &mut events);
        }
        self.dispatch(&mut events);
        Ok(events)
    }

    fn process_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        let line = if self.first_line {
            self.first_line = false;
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };

        if line.is_empty() {
            self.dispatch(events);
            return;
        }
        // 以冒号开头的行是注释，例如 `: keepalive`，直接忽略。
        if line.starts_with(':') {
            return;
        }

        let (field, value) = match line.find(':') {
            Some(index) => {
                let value = &line[index + 1..];
                (&line[..index], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (line, ""),
        };

        match field {
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            "event" => self.event = Some(value.to_string()),
            // id / retry 以及未知字段与本协议无关，忽略。
            _ => {}
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        if self.data.is_empty() {
            // 只有 event 字段没有 data 时不派发。
            self.event = None;
            return;
        }
        if self.data.ends_with('\n') {
            self.data.pop();
        }
        let data = std::mem::take(&mut self.data);
        let event = self.event.take();
        events.push(SseEvent { event, data });
    }
}

/// 寻找完整的一行结尾；如果块以孤立的 CR 结束，需要等待下一块判断是否为 CRLF。
fn find_line_end(bytes: &[u8]) -> Option<(usize, usize)> {
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'\n' => return Some((index, 1)),
            b'\r' => {
                return match bytes.get(index + 1) {
                    Some(b'\n') => Some((index, 2)),
                    Some(_) => Some((index, 1)),
                    None => None,
                };
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(event: &str, data: &str) -> SseEvent {
        SseEvent {
            event: Some(event.to_string()),
            data: data.to_string(),
        }
    }

    #[test]
    fn parses_multiple_events_and_ignores_keepalive() {
        let raw = concat!(
            ": keepalive\r\n\r\n",
            "event: accepted\r\n",
            "data: {\"type\":\"accepted\",\"seq\":1}\r\n\r\n",
            "event: message\n",
            "data: {\"type\":\"message\",\"seq\":2}\n\n",
        );
        let mut parser = SseParser::new();
        let events = parser.feed(raw.as_bytes()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("accepted"));
        assert_eq!(events[0].data, "{\"type\":\"accepted\",\"seq\":1}");
        assert_eq!(events[1].event.as_deref(), Some("message"));
        assert!(parser.finish().unwrap().is_empty());
    }

    #[test]
    fn handles_arbitrary_chunk_boundaries_including_crlf_and_utf8() {
        let raw = concat!(
            ": keepalive\r\n\r\n",
            "event: message\r\n",
            "data: {\"text\":\"你好，世界 🌍\"}\r\n\r\n",
            "event: run.finished\n",
            "data: {\"status\":\"done\"}\n\n",
        );
        let bytes = raw.as_bytes();
        for chunk_size in 1..=7 {
            let mut parser = SseParser::new();
            let mut events = Vec::new();
            for chunk in bytes.chunks(chunk_size) {
                events.extend(parser.feed(chunk).unwrap());
            }
            events.extend(parser.finish().unwrap());
            assert_eq!(events.len(), 2, "chunk_size={chunk_size}");
            assert_eq!(events[0].data, "{\"text\":\"你好，世界 🌍\"}");
            assert_eq!(events[1], ev("run.finished", "{\"status\":\"done\"}"));
        }
    }

    #[test]
    fn joins_multiline_data_and_handles_comments_inside_event() {
        let mut parser = SseParser::new();
        let events = parser
            .feed(b"event: message\ndata: line one\ndata: line two\n: comment\n\n")
            .unwrap();
        assert_eq!(events, vec![ev("message", "line one\nline two")]);
    }

    #[test]
    fn strips_bom_and_handles_cr_only_and_eof_without_blank_line() {
        let mut parser = SseParser::new();
        let mut events = parser
            .feed("\u{feff}event: message\rdata: {\"ok\":true}\r\r".as_bytes())
            .unwrap();
        // 末尾的 CR 可能是一个跨分块的 CRLF 的开头，因此流结束（或下一块到达）时才派发。
        events.extend(parser.finish().unwrap());
        assert_eq!(events, vec![ev("message", "{\"ok\":true}")]);

        let mut parser = SseParser::new();
        let first = parser.feed(b"event: message\ndata: tail").unwrap();
        assert!(first.is_empty());
        let tail = parser.finish().unwrap();
        assert_eq!(tail, vec![ev("message", "tail")]);
    }

    #[test]
    fn a_comment_only_stream_produces_no_events() {
        let mut parser = SseParser::new();
        assert!(
            parser
                .feed(b": keepalive\n\n: keepalive\n\n")
                .unwrap()
                .is_empty()
        );
        assert!(parser.finish().unwrap().is_empty());
    }
}
