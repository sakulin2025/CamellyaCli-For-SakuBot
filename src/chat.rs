//! 默认的持续对话：WebSocket + 内联终端或普通行式输入输出。

use crate::api::authorization_header;
use crate::config::{self, AppConfig};
use crate::progress::Progress;
use crate::protocol::{
    DeviceAccess, RunStatus, SOURCE_CONTINUOUS, build_ask_payload, describe_disconnect_reason,
    describe_protocol_error, event_type, format_message_event, persona_display_name,
    validate_outgoing_text,
};
use crate::terminal::{Action, TargetStatus, Ui};
use crossterm::event::{Event, EventStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::HashSet;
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
    ui: Option<Ui>,
    link: LinkState,
    interactive: bool,
    ever_connected: bool,
    stdin_closed: bool,
    prompt_visible: bool,
    username: Option<String>,
    device_access_hint: Option<String>,
    first_target: Option<String>,
    /// 已发出但尚未随 run.finished 收尾的本地 request_id。
    pending: HashSet<String>,
    active_runs: HashSet<String>,
    progress: Progress,
    seen_parts: HashSet<(String, u64)>,
}

impl ChatState {
    fn new(
        interactive: bool,
        username: Option<String>,
        device_access_hint: Option<String>,
        first_target: Option<String>,
    ) -> Self {
        Self {
            ui: None,
            link: LinkState::Connecting,
            interactive,
            ever_connected: false,
            stdin_closed: false,
            prompt_visible: false,
            username,
            device_access_hint,
            first_target,
            pending: HashSet::new(),
            active_runs: HashSet::new(),
            progress: Progress::default(),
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
            && self.ui.is_none()
            && self.link == LinkState::Connected
            && !self.stdin_closed
            && !self.prompt_visible
            && self.is_idle()
        {
            print!("{}", input_prompt(self.username.as_deref()));
            let _ = io::stdout().flush();
            self.prompt_visible = true;
        }
    }

    fn print_assistant(&mut self, text: &str, prefix: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(ui) = &mut self.ui {
            ui.message(prefix, text);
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

    fn notice(&mut self, line: String) {
        if let Some(ui) = &mut self.ui {
            ui.notice(line);
        } else {
            eprintln!("{line}");
        }
    }

    fn handle_event(&mut self, event: &Value) -> ServerFlow {
        self.clear_prompt_line();
        let kind = event_type(event);
        if let Some(ui) = &mut self.ui {
            ui.event(event);
        } else if let Some(line) = self.progress.line(event) {
            self.notice(line);
        }

        match kind {
            Some("connected") => {
                self.link = LinkState::Connected;
                self.ever_connected = true;
            }
            Some("waiting") => {
                self.link = LinkState::Waiting;
                self.notice("[等待] 另一台设备正在使用，按 Ctrl+C 取消。".into());
            }
            Some("draining") => {
                self.link = LinkState::Draining;
                self.notice("[等待] 当前任务完成后将切换到另一台设备。".into());
            }
            Some("resumed") => {
                self.link = LinkState::Connected;
                self.notice("[已恢复] 可以继续输入。".into());
            }
            Some("disconnected") => {
                let reason = event
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.link = LinkState::Closed;
                self.notice(format!("[连接结束] {}", describe_disconnect_reason(reason)));
                if !self.is_idle() {
                    self.notice(
                        "[提示] 仍有任务未确认，请查看网页历史，不要重复发送原问题。".into(),
                    );
                }
                return ServerFlow::Closed;
            }
            Some("run.started") => {
                if let Some(run_id) = event.get("run_id").and_then(Value::as_str) {
                    self.active_runs.insert(run_id.to_string());
                }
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
                if self.active_runs.is_empty() {
                    self.progress.clear();
                }
                if let Some(line) = RunStatus::from_event(event).problem_line() {
                    self.notice(line);
                }
            }
            Some("message") => {
                if let Some(text) = format_message_event(event, &mut self.seen_parts) {
                    let prefix = assistant_prefix(event);
                    self.print_assistant(&text, &prefix);
                }
            }
            Some("error") => {
                let code = event.get("code").and_then(Value::as_str);
                self.notice(format!("[错误] {}", describe_protocol_error(code)));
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

        ServerFlow::Continue
    }

    async fn handle_input(&mut self, line: &str, ws: &mut WsStream) -> Result<InputAction, String> {
        self.prompt_visible = false;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(InputAction::Continue);
        }
        if matches!(trimmed, "/quit" | "/exit") {
            return Ok(InputAction::Quit);
        }
        if self.link != LinkState::Connected {
            self.notice("[提示] 当前不可发送，请等待连接恢复。".into());
            return Ok(InputAction::Continue);
        }
        if let Err(err) = validate_outgoing_text(line) {
            self.notice(format!("[提示] {err}"));
            return Ok(InputAction::Continue);
        }

        self.send_question(line, ws).await?;
        if let Some(ui) = &mut self.ui {
            ui.clear_draft();
        }
        Ok(InputAction::Continue)
    }

    async fn send_question(&mut self, line: &str, ws: &mut WsStream) -> Result<(), String> {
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
            self.first_target.as_deref(),
        );
        ws.send(Message::text(payload.to_string()))
            .await
            .map_err(|_| self.connection_problem("发送问题失败"))?;
        self.pending.insert(request_id);
        if let Some(ui) = &mut self.ui {
            ui.sent(input_prompt(self.username.as_deref()), line);
        }
        if let Some(target) = self.first_target.take() {
            self.notice(format!("已携带目标对象 {target}"));
        }
        Ok(())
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
                self.notice(format!("[连接结束] 关闭码 {code}：{reason}"));
            }
            None => self.notice("[连接结束] 服务端关闭了连接。".into()),
        }
        if !self.is_idle() {
            self.notice("[提示] 仍有任务未确认，请查看网页历史，不要重复发送原问题。".into());
        }
        ServerFlow::Closed
    }
}

/// 给 close frame 一个短别名，避免与结构体字段和其他导入混淆。
mod tungstenite_close {
    pub use tokio_tungstenite::tungstenite::protocol::CloseFrame;
}

/// 回复前缀优先使用 `message` 顶层的人格显示名称（例如 `默认人格> `）。
/// 字段缺失或为空时沿用原来的 `助手> `，兼容旧实例。
fn assistant_prefix(event: &Value) -> String {
    match persona_display_name(event) {
        Some(name) => format!("{name}> "),
        None => "助手> ".to_string(),
    }
}

/// 输入提示：配置了非空用户名时显示 `{用户名}> `，否则沿用 `你> `。
fn input_prompt(username: Option<&str>) -> String {
    match username.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{name}> "),
        None => "你> ".to_string(),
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

/// 启动持续对话。只有收到 `connected` 后才可发送提问。
pub async fn run_chat(
    config: &AppConfig,
    token: &str,
    initial_message: Option<String>,
    target: Option<String>,
) -> Result<(), String> {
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

    let (ws, _response) = match tokio::time::timeout(HANDSHAKE_TIMEOUT, connect_async(request))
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
    let inline = interactive
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var_os("TERM").is_none_or(|v| v != "dumb");
    let mut state = ChatState::new(
        interactive,
        config.username.clone(),
        config.device_access_hint.clone(),
        target,
    );

    // 用独立 OS 线程读取标准输入；不占用 Tokio 的阻塞线程池，退出时不会拖住进程。
    let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();
    if inline && let Ok(ui) = Ui::open() {
        state.ui = Some(ui);
        drop(line_tx);
    } else {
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
    }
    run_session(ws, state, line_rx, initial_message).await
}

async fn run_session(
    mut ws: WsStream,
    mut state: ChatState,
    mut line_rx: mpsc::UnboundedReceiver<String>,
    mut initial_message: Option<String>,
) -> Result<(), String> {
    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());

    let mut keys = if state.ui.is_some() {
        EventStream::new().left_stream()
    } else {
        futures_util::stream::pending().right_stream()
    };
    let mut timer = tokio::time::interval(Duration::from_millis(90));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let animate = state.ui.as_ref().is_some_and(|ui| ui.is_animating());
        let mut submission = None;
        let mut interrupt = false;
        tokio::select! {
            _ = timer.tick(), if animate => {
                if let Some(ui) = &mut state.ui {
                    ui.advance();
                }
            }
            key = keys.next() => {
                match key {
                    Some(Ok(Event::Key(key))) => {
                        let Some(ui) = &mut state.ui else { continue };
                        match ui.key(key, state.stdin_closed) {
                            Action::Interrupt => interrupt = true,
                            Action::Submit(text) => submission = Some(text),
                            Action::Edit => {}
                        }
                    }
                    Some(Ok(Event::Resize(..))) => {}
                    Some(Ok(_)) => continue,
                    _ => return Err("终端输入已断开。".into()),
                }
            }
            signal = &mut ctrl_c => {
                state.clear_prompt_line();
                if signal.is_err() {
                    return Err("无法监听中断信号，已断开连接。".into());
                }
                interrupt = true;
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

            maybe_line = line_rx.recv(), if state.ui.is_none() && state.ever_connected && !state.stdin_closed => {
                submission = maybe_line;
                if submission.is_none() {
                    state.stdin_closed = true;
                    state.clear_prompt_line();
                }
            }
        }
        if interrupt {
            if state.link == LinkState::Waiting {
                let _ = ws.send(Message::text(r#"{"type":"cancel_wait"}"#)).await;
            }
            break;
        }
        if let Some(line) = submission
            && state.handle_input(&line, &mut ws).await? == InputAction::Quit
        {
            if state.is_idle() {
                break;
            }
            state.notice("[退出] 等待已提交的问题完成…".into());
            state.stdin_closed = true;
            state.clear_prompt_line();
        }

        // 首次 connected 后先发送命令行消息，再显示提示符或处理已排队的输入。
        if state.link == LinkState::Connected
            && let Some(text) = initial_message.take()
        {
            state.send_question(&text, &mut ws).await?;
        }
        if let Some(ui) = &mut state.ui {
            let prompt = if state.stdin_closed {
                "退出中> ".into()
            } else if state.link == LinkState::Connected {
                input_prompt(state.username.as_deref())
            } else {
                "等待中> ".into()
            };
            let target = match (&state.first_target, &state.device_access_hint) {
                (None, _) => TargetStatus::None,
                (Some(_), Some(_)) => TargetStatus::Attached,
                (Some(_), None) => TargetStatus::MissingHint,
            };
            ui.redraw(&prompt, target)
                .map_err(|err| format!("终端刷新失败：{err}"))?;
        } else {
            state.show_prompt_if_ready();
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

    #[tokio::test]
    async fn initial_message_waits_for_connection_and_allows_follow_up() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let client = async {
            let (ws, _) = connect_async(url).await.unwrap();
            let state = ChatState::new(false, None, None, Some("a.txt".into()));
            run_session(ws, state, rx, Some("字段1 字段2".into()))
                .await
                .unwrap();
        };
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(socket).await.unwrap();
            ws.send(Message::text(r#"{"type":"waiting"}"#))
                .await
                .unwrap();
            ws.send(Message::Ping(Default::default())).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_pong());
            ws.send(Message::text(r#"{"type":"connected"}"#))
                .await
                .unwrap();

            for expected in ["字段1 字段2", "继续"] {
                let frame = ws.next().await.unwrap().unwrap();
                let ask = parse_event_text(frame.to_text().unwrap()).unwrap();
                assert_eq!(ask["type"], "ask");
                assert_eq!(ask["text"], expected);
                if expected == "继续" {
                    assert!(ask.get("source_fields").is_none());
                } else {
                    assert_eq!(ask["source_fields"], json!({"目标对象":"a.txt"}));
                }
                let done =
                    json!({"type":"run.finished","status":"done","request_id":ask["request_id"]});
                ws.send(Message::text(done.to_string())).await.unwrap();
                if expected != "继续" {
                    for kind in ["draining", "resumed"] {
                        ws.send(Message::text(json!({"type":kind}).to_string()))
                            .await
                            .unwrap();
                    }
                    ws.send(Message::Ping(Default::default())).await.unwrap();
                    assert!(ws.next().await.unwrap().unwrap().is_pong());
                    tx.send("继续".into()).unwrap();
                }
            }
            drop(tx);
            assert!(ws.next().await.unwrap().unwrap().is_close());
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap();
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
    fn input_prompt_uses_username_when_provided() {
        assert_eq!(input_prompt(Some("小林")), "小林> ");
        assert_eq!(input_prompt(Some("sakulin")), "sakulin> ");
        assert_eq!(input_prompt(Some("  小林  ")), "小林> ");
        assert_eq!(input_prompt(None), "你> ");
        assert_eq!(input_prompt(Some("")), "你> ");
        assert_eq!(input_prompt(Some("   ")), "你> ");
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
        let mut state = ChatState::new(false, None, None, None);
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
