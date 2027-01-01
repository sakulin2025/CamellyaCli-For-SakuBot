//! HTTP 接口：验证连接（GET /api/conversation-sources）与无头单次询问（POST + SSE）。

use crate::config::{self, AppConfig};
use crate::progress::Progress;
use crate::protocol::{
    DeviceAccess, RunStatus, SOURCE_HEADLESS, build_ask_payload, describe_disconnect_reason,
    describe_protocol_error, event_type, format_message_event, validate_outgoing_text,
};
use crate::sse::SseParser;
use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::time::Duration;
use uuid::Uuid;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointState {
    Disconnected,
    Connected,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationOutcome {
    /// 200，找到 `messaging.endpoint`。
    Ready(EndpointState),
    /// 200，但 `items` 中没有会话端点。
    EndpointDisabled,
    /// 401。
    InvalidToken,
    /// 404、返回网页或响应结构不符。
    InvalidAddress,
    /// 超时、连接失败或证书错误。不会绕过证书校验。
    Unreachable,
    UnexpectedStatus(u16),
}

pub fn build_http_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("camellya/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("无法初始化 HTTP 客户端：{err}"))
}

/// 只接受单个 `Authorization` 值；拒绝空令牌和含换行等非法字符的令牌。
pub fn authorization_header(token: &str) -> Result<HeaderValue, String> {
    if token.is_empty() {
        return Err("访问密钥不能为空。".to_string());
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "访问密钥包含无效字符。".to_string())?;
    value.set_sensitive(true);
    Ok(value)
}

/// 纯解析逻辑：先确认是 JSON 且 `items` 是数组，再按 `id` 查找会话端点。
/// 不依赖名称、数组位置或 `current`，也不根据 `available` 判定是否可用。
pub fn parse_sources_response(body: &[u8]) -> ValidationOutcome {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return ValidationOutcome::InvalidAddress;
    };
    let Some(items) = value.get("items").and_then(Value::as_array) else {
        return ValidationOutcome::InvalidAddress;
    };
    let Some(endpoint) = items
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some("messaging.endpoint"))
    else {
        return ValidationOutcome::EndpointDisabled;
    };

    let state = match endpoint.get("connection_state").and_then(Value::as_str) {
        Some("disconnected") => EndpointState::Disconnected,
        Some("connected") => EndpointState::Connected,
        Some(other) => EndpointState::Other(other.to_string()),
        None => EndpointState::Other("未知".to_string()),
    };
    ValidationOutcome::Ready(state)
}

/// 只读验证：不会发消息、唤醒 Agent 或接管已有连接。
pub async fn validate_connection(
    client: &Client,
    base_url: &str,
    token: &str,
) -> ValidationOutcome {
    let Ok(authorization) = authorization_header(token) else {
        return ValidationOutcome::InvalidToken;
    };

    let response = match client
        .get(config::sources_url(base_url))
        .header(AUTHORIZATION, authorization)
        .timeout(VALIDATE_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            if std::env::var_os("CAMELLYA_DEBUG").is_some() {
                eprintln!("[debug] validation request failed: {err:?}");
            }
            return ValidationOutcome::Unreachable;
        }
    };

    match response.status().as_u16() {
        200 => {}
        401 => return ValidationOutcome::InvalidToken,
        404 => return ValidationOutcome::InvalidAddress,
        other => return ValidationOutcome::UnexpectedStatus(other),
    }

    match response.bytes().await {
        Ok(body) => parse_sources_response(&body),
        Err(_) => ValidationOutcome::Unreachable,
    }
}

#[derive(Debug)]
enum StreamAction {
    Continue,
    Finished(RunStatus),
}

fn write_answer_block<W: Write>(out: &mut W, text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    out.write_all(text.as_bytes())
        .and_then(|_| {
            if text.ends_with('\n') {
                Ok(())
            } else {
                out.write_all(b"\n")
            }
        })
        .and_then(|_| out.flush())
        .map_err(|err| format!("无法写入标准输出：{err}"))
}

#[derive(Default)]
struct StreamState {
    seen_parts: HashSet<(String, u64)>,
    progress: Option<Progress>,
}

/// 无头模式的状态信息写到 stderr，回答正文只写到 stdout。
fn handle_stream_event<W: Write, R: Write>(
    event: &Value,
    state: &mut StreamState,
    out: &mut W,
    status_out: &mut R,
) -> Result<StreamAction, String> {
    if let Some(line) = state.progress.as_mut().and_then(|p| p.line(event)) {
        let _ = writeln!(status_out, "{line}");
        let _ = status_out.flush();
    }
    match event_type(event) {
        Some("message") => {
            if let Some(text) = format_message_event(event, &mut state.seen_parts) {
                write_answer_block(out, &text)?;
            }
        }
        Some("run.finished") => {
            let status = RunStatus::from_event(event);
            if let Some(line) = status.problem_line() {
                let _ = writeln!(status_out, "{line}");
                let _ = status_out.flush();
            }
            return Ok(StreamAction::Finished(status));
        }
        Some("disconnected") => {
            let reason = event
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Err(format!(
                "连接结束（{}），结果未确认；请先查看网页历史，不要重复发送原问题。",
                describe_disconnect_reason(reason)
            ));
        }
        Some("error") => {
            let code = event.get("code").and_then(Value::as_str);
            return Err(describe_protocol_error(code));
        }
        // 未知事件按规范跳过，继续读取后续帧。
        _ => {}
    }
    Ok(StreamAction::Continue)
}

fn describe_ask_http_error(status: u16) -> String {
    match status {
        401 => "访问密钥无效，请运行 `camellya --init` 更新令牌。".to_string(),
        404 => {
            "请求失败（HTTP 404）：请检查 SakuBot 地址和路径前缀，或运行 `camellya --init` 重新验证连接。"
                .to_string()
        }
        403 => "请求被拒绝（HTTP 403）：请检查访问密钥权限或实例设置。".to_string(),
        other => format!("请求失败（HTTP {other}），请稍后重试或检查实例状态。"),
    }
}

/// 单次询问：POST + SSE，收到 run.finished 或 disconnected 为止。
///
/// 提前断线时返回错误且不会自动重发问题。
pub async fn ask_once<W: Write, R: Write>(
    client: &Client,
    config: &AppConfig,
    token: &str,
    text: &str,
    target: Option<&str>,
    out: &mut W,
    status_out: &mut R,
) -> Result<RunStatus, String> {
    validate_outgoing_text(text)?;
    let authorization = authorization_header(token)?;
    let request_id = Uuid::new_v4().simple().to_string();
    // 目录取本次调用时终端进程的实际工作目录；未启用设备访问时不查询也不发送。
    let directory = if config.device_access_hint.is_some() {
        Some(config::current_directory()?)
    } else {
        None
    };
    let device_access = config
        .device_access_hint
        .as_deref()
        .zip(directory.as_deref())
        .map(|(hint, directory)| DeviceAccess { hint, directory });
    let payload = build_ask_payload(
        text,
        &request_id,
        config.username.as_deref(),
        SOURCE_HEADLESS,
        false,
        device_access,
        target,
    );

    let response = client
        .post(config::ask_url(&config.base_url))
        .header(AUTHORIZATION, authorization)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream")
        .json(&payload)
        .send()
        .await
        .map_err(|_| {
            "暂时无法连接实例，请检查网络、地址和证书后重试。若已发出请求，请先查看网页历史，不要重复发送。"
                .to_string()
        })?;

    let status = response.status().as_u16();
    if status != 200 {
        return Err(describe_ask_http_error(status));
    }

    let mut stream = response.bytes_stream();
    let mut parser = SseParser::new();
    let mut state = StreamState {
        progress: std::io::stderr().is_terminal().then(Progress::default),
        ..StreamState::default()
    };
    let mut finished: Option<RunStatus> = None;

    'read: while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            "响应流中断，结果未确认；请先查看网页历史，不要重复发送原问题。".to_string()
        })?;
        let events = parser
            .feed(&chunk)
            .map_err(|err| format!("{err} 结果未确认；请先查看网页历史。"))?;
        for event in events {
            let Ok(event) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            match handle_stream_event(&event, &mut state, out, status_out)? {
                StreamAction::Continue => {}
                StreamAction::Finished(run_status) => {
                    finished = Some(run_status);
                    break 'read;
                }
            }
        }
    }

    if finished.is_none() {
        let events = parser
            .finish()
            .map_err(|err| format!("{err} 结果未确认；请先查看网页历史。"))?;
        for event in events {
            let Ok(event) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            if let StreamAction::Finished(run_status) =
                handle_stream_event(&event, &mut state, out, status_out)?
            {
                finished = Some(run_status);
                break;
            }
        }
    }

    finished.ok_or_else(|| {
        "响应流提前结束，结果未确认；请先查看网页历史，不要重复发送原问题。".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_endpoint_by_id_instead_of_name_or_position() {
        let body = r#"{
            "current": "messaging.web",
            "items": [
                {"id": "other", "name": "会话端点", "connection_state": "connected"},
                {"id": "messaging.endpoint", "name": "任意名称", "connection_state": "disconnected", "available": false}
            ]
        }"#;
        assert_eq!(
            parse_sources_response(body.as_bytes()),
            ValidationOutcome::Ready(EndpointState::Disconnected)
        );
    }

    #[test]
    fn distinguishes_missing_endpoint_from_bad_address() {
        assert_eq!(
            parse_sources_response(br#"{"current":"messaging.web","items":[]}"#),
            ValidationOutcome::EndpointDisabled
        );
        assert_eq!(
            parse_sources_response(b"<html>Not a bot</html>"),
            ValidationOutcome::InvalidAddress
        );
        assert_eq!(
            parse_sources_response(br#"{"items": "not-an-array"}"#),
            ValidationOutcome::InvalidAddress
        );
    }

    #[test]
    fn reports_connected_endpoint() {
        let body = br#"{"items":[{"id":"messaging.endpoint","connection_state":"connected","available":false}]}"#;
        assert_eq!(
            parse_sources_response(body),
            ValidationOutcome::Ready(EndpointState::Connected)
        );
    }

    #[test]
    fn authorization_rejects_empty_or_multiline_tokens() {
        assert!(authorization_header("").is_err());
        assert!(authorization_header("abc\r\nX-Evil: 1").is_err());
        let header = authorization_header("secret").unwrap();
        assert!(header.is_sensitive());
        assert_eq!(header.to_str().unwrap(), "Bearer secret");
    }

    #[test]
    fn progress_stays_separate_from_answers_after_tool_failure() {
        let mut state = StreamState {
            progress: Some(Progress::default()),
            ..StreamState::default()
        };
        let mut out = Vec::new();
        let mut status = Vec::new();
        for event in [
            json!({"type":"run.started"}),
            json!({"type":"tool.started","call_id":"c1","name":"搜索"}),
            json!({"type":"tool.failed","call_id":"c1"}),
            json!({"type":"message","content":{"type":"text","text":"请稍后重试。"}}),
        ] {
            handle_stream_event(&event, &mut state, &mut out, &mut status).unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), "请稍后重试。\n");
        assert_eq!(
            String::from_utf8(status).unwrap(),
            "[思考中]\n[调用工具] 搜索\n[工具失败] 搜索\n"
        );
    }

    #[test]
    fn stream_handler_outputs_ordered_messages_and_ignores_duplicates() {
        let mut state = StreamState::default();
        let mut out = Vec::new();
        let mut status = Vec::new();
        let events = [
            json!({"type":"accepted","seq":1}),
            json!({"type":"run.started","seq":2}),
            json!({"type":"message","response_id":"m1","part_index":0,"content":{"type":"text","text":"上午有一次组会。"}}),
            json!({"type":"message","response_id":"m1","part_index":0,"content":{"type":"text","text":"上午有一次组会。"}}),
            json!({"type":"message","response_id":"m2","part_index":0,"content":{"type":"text","text":"下午没有已登记的安排。"}}),
            json!({"type":"run.finished","status":"done"}),
        ];
        let mut final_action = None;
        for event in &events {
            if let StreamAction::Finished(status) =
                handle_stream_event(event, &mut state, &mut out, &mut status).unwrap()
            {
                final_action = Some(status);
            }
        }
        assert_eq!(final_action, Some(RunStatus::Done));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "上午有一次组会。\n下午没有已登记的安排。\n"
        );
        // 无头模式成功完成时，标准错误不输出已受理、处理中、已完成等进度日志。
        assert!(status.is_empty());
    }

    #[test]
    fn stream_handler_only_logs_abnormal_finish_and_keeps_partial_answer() {
        for (finish, expected) in [
            ("failed", "[失败] 已保留已收到的内容。\n"),
            ("interrupted", "[已中断] 已保留已收到的内容。\n"),
            ("cancelled", "[已结束] 状态：cancelled\n"),
        ] {
            let mut state = StreamState::default();
            let mut out = Vec::new();
            let mut status = Vec::new();
            let events = [
                json!({"type":"accepted","seq":1}),
                json!({"type":"run.started","seq":2}),
                json!({"type":"message","response_id":"m1","part_index":0,"content":{"type":"text","text":"已产生的部分回复。"}}),
                json!({"type":"run.finished","status":finish}),
            ];
            for event in &events {
                handle_stream_event(event, &mut state, &mut out, &mut status).unwrap();
            }
            assert_eq!(String::from_utf8(out).unwrap(), "已产生的部分回复。\n");
            assert_eq!(String::from_utf8(status).unwrap(), expected);
        }
    }

    #[test]
    fn stream_handler_reports_disconnect_as_unconfirmed() {
        let mut state = StreamState::default();
        let mut out = Vec::new();
        let mut status = Vec::new();
        let err = handle_stream_event(
            &json!({"type":"disconnected","reason":"reconnect: false"}),
            &mut state,
            &mut out,
            &mut status,
        )
        .unwrap_err();
        assert!(err.contains("结果未确认"));
    }
}
