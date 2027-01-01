//! 会话端点共享的 JSON 事件约定与文本格式化。

use serde_json::{Map, Value};
use std::collections::HashSet;

pub const MAX_TEXT_CHARS: usize = 200_000;
/// 持续对话（WebSocket）请求携带的来源标识。
pub const SOURCE_CONTINUOUS: &str = "camellya-terminal-cli";
/// 无头模式（一次性问答）请求携带的来源标识。
pub const SOURCE_HEADLESS: &str = "camellya-terminal-cli(headless)";

/// 启用设备访问后，随每次提问发送的 `source_fields` 内容。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceAccess<'a> {
    pub hint: &'a str,
    pub directory: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    Done,
    Failed,
    Interrupted,
    Other(String),
}

impl RunStatus {
    pub fn from_event(event: &Value) -> Self {
        match event.get("status").and_then(Value::as_str) {
            Some("done") => Self::Done,
            Some("failed") => Self::Failed,
            Some("interrupted") => Self::Interrupted,
            Some(other) => Self::Other(other.to_string()),
            None => Self::Other("未知".to_string()),
        }
    }

    pub fn is_done(&self) -> bool {
        matches!(self, Self::Done)
    }

    /// 正常完成不产生状态日志；只有失败、中断或未知结束状态才返回需要提示的一行。
    pub fn problem_line(&self) -> Option<String> {
        match self {
            Self::Done => None,
            Self::Failed => Some("[失败] 已保留已收到的内容。".to_string()),
            Self::Interrupted => Some("[已中断] 已保留已收到的内容。".to_string()),
            Self::Other(status) => Some(format!("[已结束] 状态：{status}")),
        }
    }
}

pub fn event_type(event: &Value) -> Option<&str> {
    event.get("type").and_then(Value::as_str)
}

/// 读取事件顶层的 `persona_name`，作为该条回复的显示名称。
///
/// 字段缺失、不是字符串、为空或只有空白时返回 `None`，由调用方回退到默认称呼。
/// 换行等控制字符会折叠为空格，保证称呼始终只占一行前缀。
pub fn persona_display_name(event: &Value) -> Option<String> {
    let raw = event.get("persona_name").and_then(Value::as_str)?;
    let normalized = raw.replace(['\r', '\n'], " ");
    let name = normalized.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

pub fn validate_outgoing_text(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("问题不能为空。".to_string());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("问题过长：最多 {MAX_TEXT_CHARS} 个字符。"));
    }
    Ok(())
}

/// 生成提问 JSON。HTTP 单次询问不带 `type`，WebSocket 帧带 `"type":"ask"`。
/// 两种方式都会携带 `source`，供 Agent 识别消息来自哪个运行模式。
/// 配置了设备访问提示时，额外携带 `source_fields.访问此设备的提示` 与 `source_fields.目录`。
pub fn build_ask_payload(
    text: &str,
    request_id: &str,
    username: Option<&str>,
    source: &str,
    websocket: bool,
    device_access: Option<DeviceAccess<'_>>,
    target: Option<&str>,
) -> Value {
    let mut payload = Map::new();
    if websocket {
        payload.insert("type".to_string(), Value::String("ask".to_string()));
    }
    payload.insert("text".to_string(), Value::String(text.to_string()));
    payload.insert(
        "request_id".to_string(),
        Value::String(request_id.to_string()),
    );
    if let Some(username) = username.filter(|name| !name.is_empty()) {
        payload.insert("username".to_string(), Value::String(username.to_string()));
    }
    if !source.is_empty() {
        payload.insert("source".to_string(), Value::String(source.to_string()));
    }
    let mut fields = Map::new();
    if let Some(access) = device_access {
        fields.insert(
            "访问此设备的提示".to_string(),
            Value::String(access.hint.to_string()),
        );
        fields.insert(
            "目录".to_string(),
            Value::String(access.directory.to_string()),
        );
    }
    if let Some(target) = target {
        fields.insert("目标对象".into(), Value::String(target.into()));
    }
    if !fields.is_empty() {
        payload.insert("source_fields".to_string(), Value::Object(fields));
    }
    Value::Object(payload)
}

/// 把一条 `message` 事件格式化为可显示的文本。
///
/// 同一次发送的多个内容块共用 `response_id`，按 `part_index` 区分；
/// 对重复的 `(response_id, part_index)` 只展示一次。
pub fn format_message_event(
    event: &Value,
    seen_parts: &mut HashSet<(String, u64)>,
) -> Option<String> {
    let content = event.get("content")?;

    if let (Some(response_id), Some(part_index)) = (
        event.get("response_id").and_then(Value::as_str),
        event.get("part_index").and_then(Value::as_u64),
    ) && !seen_parts.insert((response_id.to_string(), part_index))
    {
        return None;
    }

    format_content(content)
}

/// 文本消息返回原文；附件类内容只显示元数据占位，不自动下载或携带令牌访问。
pub fn format_content(content: &Value) -> Option<String> {
    let kind = content.get("type").and_then(Value::as_str)?;

    if kind == "text" {
        return content
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    let label = match kind {
        "image" => "图片",
        "audio" => "音频",
        "video" => "视频",
        "file" => "文件",
        _ => return Some(format!("[暂不支持的回复内容类型：{kind}]")),
    };

    let clean = |key: &str| {
        content
            .get(key)
            .and_then(Value::as_str)
            .map(|value| value.replace(['\r', '\n'], " "))
            .filter(|value| !value.is_empty())
    };
    let name = clean("name");
    let mime = clean("mime");
    let url = clean("url");

    let mut line = format!("[{label}]");
    if let Some(name) = name {
        line.push(' ');
        line.push_str(&name);
    }
    if let Some(mime) = mime {
        line.push_str(&format!(" ({mime})"));
    }
    if let Some(url) = url {
        line.push(' ');
        line.push_str(&url);
    }
    Some(line)
}

pub fn describe_protocol_error(code: Option<&str>) -> String {
    match code {
        Some("busy") => "当前无法发送：实例正忙。".to_string(),
        Some("duplicate_request") => "当前无法发送：请求 ID 重复。".to_string(),
        Some("invalid_request") => "当前无法发送：请求格式无效。".to_string(),
        Some(other) => format!("服务端返回错误：{other}"),
        None => "服务端返回了一个未知错误。".to_string(),
    }
}

/// 将关闭码或 disconnected.reason 转为易读提示。
pub fn describe_disconnect_reason(reason: &str) -> String {
    match reason {
        "cancelled" => "已取消等待（cancelled）".to_string(),
        "replaced" => "已在另一台设备连接（replaced）".to_string(),
        "busy" => "已有设备等待接入，请稍后手动重试（busy）".to_string(),
        "disabled" => "实例已关闭会话端点（disabled）".to_string(),
        "" => "服务端结束了连接".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ws_payload_has_type_source_and_optional_username() {
        let payload = build_ask_payload(
            "你好",
            "req-1",
            Some("小林"),
            SOURCE_CONTINUOUS,
            true,
            None,
            None,
        );
        assert_eq!(payload["type"], "ask");
        assert_eq!(payload["text"], "你好");
        assert_eq!(payload["request_id"], "req-1");
        assert_eq!(payload["username"], "小林");
        assert_eq!(payload["source"], "camellya-terminal-cli");
        assert!(payload.get("source_fields").is_none());

        let http_payload =
            build_ask_payload("你好", "req-2", None, SOURCE_HEADLESS, false, None, None);
        assert!(http_payload.get("type").is_none());
        assert!(http_payload.get("username").is_none());
        assert!(http_payload.get("source_fields").is_none());
        assert_eq!(http_payload["request_id"], "req-2");
        assert_eq!(http_payload["source"], "camellya-terminal-cli(headless)");
    }

    #[test]
    fn device_access_is_sent_as_source_fields_in_both_modes() {
        let access = DeviceAccess {
            hint: "通过 Tailscale SSH 访问 actre@100.64.0.10",
            directory: r"D:\Projects\camellya-cli",
        };
        for (websocket, source) in [(true, SOURCE_CONTINUOUS), (false, SOURCE_HEADLESS)] {
            let payload = build_ask_payload(
                "看一下这个目录",
                "req-access",
                Some("小林"),
                source,
                websocket,
                Some(access),
                None,
            );
            assert_eq!(
                payload["source_fields"],
                json!({
                    "访问此设备的提示": "通过 Tailscale SSH 访问 actre@100.64.0.10",
                    "目录": r"D:\Projects\camellya-cli"
                })
            );
            // 扩展参数不应改变原有的来源标识、用户名和文本字段。
            assert_eq!(payload["source"], source);
            assert_eq!(payload["username"], "小林");
            assert_eq!(payload["text"], "看一下这个目录");
            let target = " ./a b.txt ";
            for device in [None, Some(access)] {
                let ask =
                    build_ask_payload("问题", "id", None, source, websocket, device, Some(target));
                let mut expected = if device.is_some() {
                    payload["source_fields"].clone()
                } else {
                    json!({})
                };
                expected["目标对象"] = json!(target);
                assert_eq!(ask["source_fields"], expected);
            }
        }
    }

    #[test]
    fn validates_question_length_in_characters() {
        assert!(validate_outgoing_text("   ").is_err());
        assert!(validate_outgoing_text("你好").is_ok());
        let limit = "好".repeat(MAX_TEXT_CHARS);
        assert!(validate_outgoing_text(&limit).is_ok());
        let too_long = "好".repeat(MAX_TEXT_CHARS + 1);
        assert!(validate_outgoing_text(&too_long).is_err());
    }

    #[test]
    fn only_abnormal_run_statuses_produce_a_problem_line() {
        let done = json!({"type": "run.finished", "status": "done"});
        assert_eq!(RunStatus::from_event(&done).problem_line(), None);

        let failed = json!({"type": "run.finished", "status": "failed"});
        assert_eq!(
            RunStatus::from_event(&failed).problem_line().as_deref(),
            Some("[失败] 已保留已收到的内容。")
        );

        let interrupted = json!({"type": "run.finished", "status": "interrupted"});
        assert_eq!(
            RunStatus::from_event(&interrupted)
                .problem_line()
                .as_deref(),
            Some("[已中断] 已保留已收到的内容。")
        );

        let other = json!({"type": "run.finished", "status": "cancelled"});
        assert_eq!(
            RunStatus::from_event(&other).problem_line().as_deref(),
            Some("[已结束] 状态：cancelled")
        );
    }

    #[test]
    fn persona_display_name_reads_top_level_name_and_handles_empty_values() {
        let event = json!({
            "type": "message",
            "persona_id": "default",
            "persona_name": "默认人格",
            "persona_avatar": "/api/personas/default/avatar/0123456789abcdef01234567",
            "content": {"type": "text", "text": "你好"}
        });
        assert_eq!(persona_display_name(&event).as_deref(), Some("默认人格"));

        // 无对应人格时字段为空字符串；缺失、null、纯空白或非字符串同样回退。
        for event in [
            json!({"persona_name": ""}),
            json!({"persona_name": "   "}),
            json!({"persona_name": null}),
            json!({"persona_name": 123}),
            json!({"type": "message", "content": {"type": "text", "text": "旧版事件"}}),
        ] {
            assert_eq!(persona_display_name(&event), None, "event: {event}");
        }

        assert_eq!(
            persona_display_name(&json!({"persona_name": "  默认人格  "})).as_deref(),
            Some("默认人格")
        );
        assert_eq!(
            persona_display_name(&json!({"persona_name": "默认\n人格"})).as_deref(),
            Some("默认 人格")
        );
    }

    #[test]
    fn formats_text_and_attachment_contents() {
        assert_eq!(
            format_content(&json!({"type": "text", "text": "上午有一次组会。"})).as_deref(),
            Some("上午有一次组会。")
        );
        assert_eq!(
            format_content(&json!({
                "type": "image",
                "name": "shot.png",
                "mime": "image/png",
                "url": "/api/conversation/files/abc"
            }))
            .as_deref(),
            Some("[图片] shot.png (image/png) /api/conversation/files/abc")
        );
        assert!(format_content(&json!({"type": "text"})).is_none());
    }

    #[test]
    fn deduplicates_message_parts_and_keeps_distinct_ones() {
        let mut seen = HashSet::new();
        let part = json!({
            "type": "message",
            "response_id": "m1",
            "part_index": 0,
            "content": {"type": "text", "text": "第一段"}
        });
        assert_eq!(
            format_message_event(&part, &mut seen).as_deref(),
            Some("第一段")
        );
        assert!(format_message_event(&part, &mut seen).is_none());

        let another = json!({
            "type": "message",
            "response_id": "m1",
            "part_index": 1,
            "content": {"type": "text", "text": "第二段"}
        });
        assert_eq!(
            format_message_event(&another, &mut seen).as_deref(),
            Some("第二段")
        );

        // 没有 response_id 的 Agent 主动消息不做去重过滤。
        let push = json!({"type": "message", "content": {"type": "text", "text": "主动消息"}});
        assert_eq!(
            format_message_event(&push, &mut seen).as_deref(),
            Some("主动消息")
        );
        assert_eq!(
            format_message_event(&push, &mut seen).as_deref(),
            Some("主动消息")
        );
    }
}
