//! 默认的持续对话：WebSocket + 简单的行式输入输出（不使用 TUI）。

use crate::api::authorization_header;
use crate::config::{self, AppConfig};
use crate::protocol::{
    DeviceAccess, RunStatus, SOURCE_CONTINUOUS, build_ask_payload, describe_disconnect_reason,
    describe_protocol_error, event_type, format_message_event, persona_display_name,
    validate_outgoing_text,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, IsTerminal, Write};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, USER_AGENT};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkState {
    Connecting,
    Connected,
    Waiting,
    Draining,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerFlow {
    Continue,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputAction {
    Continue,
    Quit,
}

struct ChatState {
    link: LinkState,
    interactive: bool,
    ever_connected: bool,
    stdin_closed: bool,
    prompt_visible: bool,
    username: Option<String>,
    device_access_hint: Option<String>,
    /// 已发出但尚未随 run.finished 收尾的本地 request_id。
    pending: HashSet<String>,
    active_runs: HashSet<String>,
    tool_labels: HashMap<String, String>,
    seen_parts: HashSet<(String, u64)>,
}

impl ChatState {
    fn new(
        interactive: bool,
        username: Option<String>,
        device_access_hint: Option<String>,
    ) -> Self {
        Self {
            link: LinkState::Connecting,
            interactive,
            ever_connected: false,
            stdin_closed: false,
            prompt_visible: false,
            username,
            device_access_hint,
            pending: HashSet::new(),
            active_runs: HashSet::new(),
            tool_labels: HashMap::new(),
            seen_parts: HashSet::new(),
        }
    }

    fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.active_runs.is_empty()
    }

    /// 异步输出（状态或主动推送）到来时，把仍停留在提示符处的那一行结束掉。
    fn clear_prompt_line(&mut self) {
        if self.prompt_visible {
            println!();
            let _ = io::stdout().flush();
            self.prompt_visible = false;
        }
    }

    fn show_prompt_if_ready(&mut self) {
        if self.interactive
            && self.link == LinkState::Connected
            && !self.stdin_closed
            && !self.prompt_visible
            && self.is_idle()
        {
            print!("你> ");
            let _ = io::stdout().flush();
            self.prompt_visible = true;
        }
    }

    fn print_assistant(&mut self, text: &str, prefix: &str) {
        if text.is_empty() {
            return;
        }
        self.clear_prompt_line();
        let mut out = io::stdout().lock();
        let _ = out.write_all(prefix.as_bytes());
        let _ = out.write_all(text.as_bytes());
        if !text.ends_with('\n') {
            let _ = out.write_all(b"\n");
        }
        let _ = out.flush();
    }

    fn handle_event(&mut self, event: &Value) -> ServerFlow {
        self.clear_prompt_line();
        let kind = event_type(event);

        match kind {
            Some("connected") => {
                self.link = LinkState::Connected;
                self.ever_connected = true;
                eprintln!("[已连接] 已连接到 SakuBot，可以开始对话。输入 /quit 退出。");
            }
            Some("waiting") => {
                self.link = LinkState::Waiting;
                eprintln!(
                    "[等待] 正在等待另一台设备释放连接，暂时无法输入。按 Ctrl+C 取消等待并退出。"
                );
            }
            Some("draining") => {
                self.link = LinkState::Draining;
                eprintln!("[等待] 完成当前任务后将在另一台设备继续，已暂停发送新问题。");
            }
            Some("resumed") => {
                self.link = LinkState::Connected;
                eprintln!("[已恢复] 等待者已离开，已恢复输入。");
            }
            Some("disconnected") => {
                let reason = event
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.link = LinkState::Closed;
                eprintln!("[连接结束] {}", describe_disconnect_reason(reason));
                if !self.is_idle() {
                    eprintln!(
                        "[提示] 仍有任务未确认结果，请前往网页历史查看，不要自动重复发送原问题。"
                    );
                }
                return ServerFlow::Closed;
            }
            Some("accepted") => {
                eprintln!("[已受理] 等待执行");
            }
            Some("run.started") => {
                if let Some(run_id) = event.get("run_id").and_then(Value::as_str) {
                    self.active_runs.insert(run_id.to_string());
                }
                eprintln!("[处理中] 正在处理…");
            }
            Some("run.finished") => {
                if let Some(run_id) = event.get("run_id").and_then(Value::as_str) {
                    self.active_runs.remove(run_id);
                }
                if let Some(request_ids) = event.get("request_ids").and_then(Value::as_array) {
                    for request_id in request_ids.iter().filter_map(Value::as_str) {
                        self.pending.remove(request_id);
                    }
                }
                if let Some(request_id) = event.get("request_id").and_then(Value::as_str) {
                    self.pending.remove(request_id);
                }
                eprintln!("{}", RunStatus::from_event(event).status_line());
            }
            Some("tool.started") => {
                let label = tool_label(event, &self.tool_labels);
                if let Some(call_id) = event.get("call_id").and_then(Value::as_str) {
                    self.tool_labels.insert(call_id.to_string(), label.clone());
                }
                eprintln!("[工具] {label} 开始");
            }
            Some("tool.completed") | Some("tool.failed") => {
                let label = tool_label(event, &self.tool_labels);
                if let Some(call_id) = event.get("call_id").and_then(Value::as_str) {
                    self.tool_labels.remove(call_id);
                }
                let outcome = if kind == Some("tool.completed") {
                    "已完成"
                } else {
                    "失败"
                };
                let duration = event
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| format!("（耗时 {ms} ms）"))
                    .unwrap_or_default();
                // 单个工具失败不代表整轮失败，继续等待本轮最终状态。
                eprintln!("[工具] {label} {outcome}{duration}");
            }
            Some("message") => {
                if let Some(text) = format_message_event(event, &mut self.seen_parts) {
                    let prefix = assistant_prefix(event);
                    self.print_assistant(&text, &prefix);
                }
            }
            Some("error") => {
                let code = event.get("code").and_then(Value::as_str);
                eprintln!("[错误] {}", describe_protocol_error(code));
                // 被拒绝的提问不会再有 run.finished；清掉对应的待完成记录以恢复输入。
                let mut removed = false;
                if let Some(request_id) = event.get("request_id").and_then(Value::as_str) {
                    removed = self.pending.remove(request_id);
                }
                if let Some(request_ids) = event.get("request_ids").and_then(Value::as_array) {
                    for request_id in request_ids.iter().filter_map(Value::as_str) {
                        removed |= self.pending.remove(request_id);
                    }
                }
                if !removed && !self.pending.is_empty() {
                    self.pending.clear();
                }
            }
            // 未知事件按协议跳过，不影响后续消息。
            _ => {}
        }

        self.show_prompt_if_ready();
        ServerFlow::Continue
    }

    async fn handle_input(&mut self, line: &str, ws: &mut WsStream) -> Result<InputAction, String> {
        self.prompt_visible = false;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            self.show_prompt_if_ready();
            return Ok(InputAction::Continue);
        }
        if matches!(trimmed, "/quit" | "/exit") {
            return Ok(InputAction::Quit);
        }
        if self.link != LinkState::Connected {
            eprintln!("[提示] 当前不可发送消息，请等待连接恢复后再试。");
            return Ok(InputAction::Continue);
        }
        if let Err(err) = validate_outgoing_text(line) {
            eprintln!("[提示] {err}");
            self.show_prompt_if_ready();
            return Ok(InputAction::Continue);
        }

        let request_id = Uuid::new_v4().simple().to_string();
        // 每次发送时读取当前终端工作目录；未启用设备访问时既不出现在请求中也不查询。
        let directory = if self.device_access_hint.is_some() {
            Some(config::current_directory()?)
        } else {
            None
        };
        let device_access = self
            .device_access_hint
            .as_deref()
            .zip(directory.as_deref())
            .map(|(hint, directory)| DeviceAccess { hint, directory });
        let payload = build_ask_payload(
            line,
            &request_id,
            self.username.as_deref(),
            SOURCE_CONTINUOUS,
            true,
            device_access,
        );
        ws.send(Message::text(payload.to_string()))
            .await
            .map_err(|_| self.connection_problem("发送问题失败"))?;
        self.pending.insert(request_id);
        Ok(InputAction::Continue)
    }

    fn connection_problem(&self, what: &str) -> String {
        if self.is_idle() {
            format!("{what}，与实例的连接已断开。未自动重连，请重新启动 camellya。")
        } else {
            format!(
                "{what}，与实例的连接已断开，结果未确认。请先查看网页历史，不要自动重复发送原问题。"
            )
        }
    }

    fn handle_close_frame(&mut self, frame: Option<tungstenite_close::CloseFrame>) -> ServerFlow {
        self.clear_prompt_line();
        self.link = LinkState::Closed;
        match frame {
            Some(frame) => {
                let code = u16::from(frame.code);
                let reason = describe_disconnect_reason(frame.reason.as_str());
                eprintln!("[连接结束] 关闭码 {code}：{reason}");
            }
            None => eprintln!("[连接结束] 服务端关闭了连接。"),
        }
        if !self.is_idle() {
            eprintln!("[提示] 仍有任务未确认结果，请前往网页历史查看，不要自动重复发送原问题。");
        }
        ServerFlow::Closed
    }
}

/// 给 close frame 一个短别名，避免与结构体字段和其他导入混淆。
mod tungstenite_close {
    pub use tokio_tungstenite::tungstenite::protocol::CloseFrame;
}

fn tool_label(event: &Value, labels: &HashMap<String, String>) -> String {
    let call_id = event.get("call_id").and_then(Value::as_str);
    if let Some(label) = call_id.and_then(|id| labels.get(id)) {
        return label.clone();
    }
    if let Some(label) = event
        .get("display")
        .and_then(|display| display.get("label"))
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
    {
        return label.to_string();
    }
    if let Some(name) = event
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    match call_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => "工具".to_string(),
    }
}

/// 回复前缀优先使用 `message` 顶层的人格显示名称（例如 `默认人格> `）。
/// 字段缺失或为空时沿用原来的 `助手> `，兼容旧实例。
fn assistant_prefix(event: &Value) -> String {
    match persona_display_name(event) {
        Some(name) => format!("{name}> "),
        None => "助手> ".to_string(),
    }
}

fn parse_event_text(text: &str) -> Option<Value> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    value.get("type").and_then(Value::as_str)?;
    Some(value)
}

fn describe_handshake_http(status: u16) -> String {
    match status {
        401 => {
            "WebSocket 握手被拒绝（HTTP 401）：访问密钥无效，请运行 `camellya --init` 更新令牌。"
                .to_string()
        }
        _ => format!(
            "WebSocket 握手被拒绝（HTTP {status}）。请运行 `camellya --init` 重新验证 SakuBot 地址、路径前缀、访问密钥，以及实例是否已开启会话端点。"
        ),
    }
}

/// 启动持续对话。只有收到 `connected` 后才显示输入提示并接受提问。
pub async fn run_chat(config: &AppConfig, token: &str) -> Result<(), String> {
    let ws_url = config::websocket_url(&config.base_url)?;
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .map_err(|_| "无法构造 WebSocket 握手请求。".to_string())?;
    request
        .headers_mut()
        .insert(AUTHORIZATION, authorization_header(token)?);
    request.headers_mut().insert(
        USER_AGENT,
        HeaderValue::from_static(concat!("camellya/", env!("CARGO_PKG_VERSION"))),
    );

    eprintln!("[连接中] 正在连接 {ws_url} …");
    let (mut ws, _response) = match tokio::time::timeout(HANDSHAKE_TIMEOUT, connect_async(request))
        .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(WsError::Http(response))) => {
            return Err(describe_handshake_http(response.status().as_u16()));
        }
        Ok(Err(_)) => {
            return Err(
                    "暂时无法建立 WebSocket 连接，请检查网络、地址、证书以及反向代理是否支持 WebSocket。"
                        .to_string(),
                );
        }
        Err(_) => {
            return Err(
                "连接超时：暂时无法建立 WebSocket 连接，请检查网络、地址和证书后重试。".to_string(),
            );
        }
    };

    let interactive = io::stdin().is_terminal();
    let mut state = ChatState::new(
        interactive,
        config.username.clone(),
        config.device_access_hint.clone(),
    );

    // 用独立 OS 线程读取标准输入；不占用 Tokio 的阻塞线程池，退出时不会拖住进程。
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    if line_tx.send(trimmed).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());

    loop {
        tokio::select! {
            signal = &mut ctrl_c => {
                state.clear_prompt_line();
                if signal.is_ok() {
                    if state.link == LinkState::Waiting {
                        let _ = ws.send(Message::text("{\"type\":\"cancel_wait\"}")).await;
                        eprintln!("[退出] 已取消等待并断开连接。");
                    } else {
                        eprintln!("[退出] 已断开连接。");
                    }
                } else {
                    eprintln!("[退出] 无法监听中断信号，已断开连接。");
                }
                break;
            }

            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(event) = parse_event_text(text.as_str())
                            && state.handle_event(&event) == ServerFlow::Closed
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Ok(text) = std::str::from_utf8(&bytes)
                            && let Some(event) = parse_event_text(text)
                            && state.handle_event(&event) == ServerFlow::Closed
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {
                        // 自动排队的 pong 在 flush 时写出。
                        let _ = ws.flush().await;
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let _ = state.handle_close_frame(frame);
                        break;
                    }
                    Some(Err(WsError::ConnectionClosed)) | None => {
                        return Err(state.connection_problem("连接意外关闭"));
                    }
                    Some(Err(_)) => {
                        return Err(state.connection_problem("连接意外中断"));
                    }
                }
            }

            maybe_line = line_rx.recv(), if state.ever_connected && !state.stdin_closed => {
                match maybe_line {
                    Some(line) => {
                        if state.handle_input(&line, &mut ws).await? == InputAction::Quit {
                            if state.is_idle() {
                                eprintln!("[退出] 再见。");
                                break;
                            }
                            // 已提交的问题仍可能产生结果：停止读取新输入，收尾后再退出。
                            eprintln!("[退出] 已收到退出请求，将等待已提交的问题完成…");
                            state.stdin_closed = true;
                            state.clear_prompt_line();
                        }
                    }
                    None => {
                        state.stdin_closed = true;
                        state.clear_prompt_line();
                    }
                }
            }
        }

        // 管道输入结束后，等待已提交的问题收到最终事件再退出。
        if state.stdin_closed && state.is_idle() {
            break;
        }
    }

    let _ = ws.close(None).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_label_prefers_display_label_then_name() {
        let mut labels = HashMap::new();
        let started = json!({
            "type": "tool.started",
            "call_id": "c1",
            "name": "raw_tool",
            "display": {"label": "读取日程"}
        });
        assert_eq!(tool_label(&started, &labels), "读取日程");
        labels.insert("c1".into(), "读取日程".into());
        assert_eq!(
            tool_label(&json!({"call_id": "c1", "name": "raw_tool"}), &labels),
            "读取日程"
        );
        assert_eq!(
            tool_label(&json!({"call_id": "c2", "name": "raw_tool"}), &labels),
            "raw_tool"
        );
        assert_eq!(tool_label(&json!({"call_id": "c3"}), &labels), "c3");
        assert_eq!(tool_label(&json!({}), &labels), "工具");
    }

    #[test]
    fn parses_only_json_events_with_type() {
        assert!(parse_event_text("{\"type\":\"connected\"}").is_some());
        assert!(parse_event_text("not json").is_none());
        assert!(parse_event_text("{\"seq\":1}").is_none());
    }

    #[test]
    fn assistant_prefix_uses_persona_name_and_falls_back_to_default() {
        let named = json!({
            "type": "message",
            "persona_id": "default",
            "persona_name": "默认人格",
            "persona_avatar": "/api/personas/default/avatar/0123456789abcdef01234567",
            "content": {"type": "text", "text": "上午有一次组会。"}
        });
        assert_eq!(assistant_prefix(&named), "默认人格> ");

        // 无对应人格、字段为空或旧版事件不包含该字段时保留原来的称呼。
        for event in [
            json!({"type": "message", "persona_name": ""}),
            json!({"type": "message", "persona_name": "   "}),
            json!({"type": "message", "persona_name": null}),
            json!({"type": "message", "content": {"type": "text", "text": "旧版事件"}}),
        ] {
            assert_eq!(assistant_prefix(&event), "助手> ", "event: {event}");
        }
    }

    #[test]
    fn handshake_401_mentions_token_others_ask_to_revalidate() {
        let unauthorized = describe_handshake_http(401);
        assert!(unauthorized.contains("密钥无效"));
        let forbidden = describe_handshake_http(403);
        assert!(!forbidden.contains("密钥无效"));
        assert!(forbidden.contains("重新验证"));
    }

    #[test]
    fn pending_request_is_cleared_when_run_finishes() {
        let mut state = ChatState::new(false, None, None);
        state.link = LinkState::Connected;
        state.pending.insert("q1".into());
        state.active_runs.insert("r1".into());
        let event = json!({
            "type": "run.finished",
            "run_id": "r1",
            "request_ids": ["q1"],
            "status": "done"
        });
        assert_eq!(state.handle_event(&event), ServerFlow::Continue);
        assert!(state.is_idle());
    }
}
