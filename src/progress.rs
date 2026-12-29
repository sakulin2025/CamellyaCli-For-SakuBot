//! 持续对话和单次询问共用的进度提示。
use crate::protocol::event_type;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub struct Progress {
    labels: HashMap<String, String>,
}

impl Progress {
    pub fn line(&mut self, event: &Value) -> Option<String> {
        let id = event["call_id"].as_str().filter(|s| !s.is_empty());
        match event_type(event)? {
            "run.started" => return Some("[思考中]".into()),
            "tool.started" => {
                let label = tool_label(event, id);
                if let Some(id) = id {
                    self.labels.insert(id.to_owned(), label.clone());
                }
                return Some(format!("[调用工具] {label}"));
            }
            "tool.completed" => {
                if let Some(id) = id {
                    self.labels.remove(id);
                }
                return None;
            }
            "tool.failed" => {}
            _ => return None,
        }
        let label = id
            .and_then(|id| self.labels.remove(id))
            .unwrap_or_else(|| tool_label(event, id));
        Some(match event["duration_ms"].as_u64() {
            Some(ms) => format!("[工具失败] {label}（{ms} ms）"),
            None => format!("[工具失败] {label}"),
        })
    }

    pub fn clear(&mut self) {
        self.labels.clear();
    }
}

pub(crate) fn tool_label(event: &Value, id: Option<&str>) -> String {
    [
        event["display"]["label"].as_str(),
        event["name"].as_str(),
        id,
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty())
    .unwrap_or("工具")
    .replace(char::is_control, " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tracks_interleaved_tools_by_call_id() {
        let mut progress = Progress::default();
        for (event, expected) in [
            (json!({"type":"accepted"}), None),
            (json!({"type":"run.started"}), Some("[思考中]")),
            (
                json!({"type":"tool.started","call_id":"a","name":"raw","display":{"label":"读取日程"}}),
                Some("[调用工具] 读取日程"),
            ),
            (
                json!({"type":"tool.started","call_id":"b","display":{"label":" "},"name":"搜索"}),
                Some("[调用工具] 搜索"),
            ),
            (
                json!({"type":"tool.failed","call_id":"b"}),
                Some("[工具失败] 搜索"),
            ),
            (
                json!({"type":"tool.completed","call_id":"a","duration_ms":42}),
                None,
            ),
            (json!({"type":"tool.failed"}), Some("[工具失败] 工具")),
            (json!({"type":"run.finished"}), None),
        ] {
            assert_eq!(progress.line(&event).as_deref(), expected);
        }
        assert!(progress.labels.is_empty());
    }
}
