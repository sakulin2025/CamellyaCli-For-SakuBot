use crate::{progress::tool_label, protocol::event_type};
use ratatui::prelude::*;
use serde_json::Value;
use std::collections::HashSet;

struct Operation {
    run: String,
    call: Option<String>,
    label: String,
}

#[derive(Default)]
pub struct Operations {
    active: Vec<Operation>,
    finished: HashSet<(String, String)>,
}

impl Operations {
    pub fn labels(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.active.iter().map(|op| op.label.as_str())
    }

    pub fn event(&mut self, e: &Value, out: &mut Vec<Line<'static>>) {
        let run = e["run_id"].as_str().unwrap_or_default();
        let call = e["call_id"].as_str().unwrap_or_default();
        let kind = event_type(e).unwrap_or_default();
        if !call.is_empty()
            && kind.starts_with("tool.")
            && self.finished.contains(&(run.into(), call.into()))
        {
            return;
        }
        let thinking = |op: &Operation| op.run == run && op.call.is_none();
        match kind {
            "run.started" if !self.active.iter().any(thinking) => {
                self.active.push(Operation {
                    run: run.into(),
                    call: None,
                    label: "思考中".into(),
                });
            }
            "tool.started" | "message" | "run.finished" => {
                if let Some(i) = self.active.iter().position(thinking) {
                    self.active.remove(i);
                    if kind != "run.finished" || e["status"] == "done" {
                        out.push("✓ 思考完成".green().into());
                    } else {
                        out.push("! 思考未完成".yellow().into());
                    }
                }
                if kind == "tool.started"
                    && !self
                        .active
                        .iter()
                        .any(|op| op.run == run && op.call.as_deref() == Some(call))
                {
                    self.active.push(Operation {
                        run: run.into(),
                        call: Some(call.into()),
                        label: tool_label(e, (!call.is_empty()).then_some(call)),
                    });
                }
                if kind == "run.finished" {
                    self.unconfirmed(Some(run), out);
                    self.finished.retain(|(id, _)| id != run);
                }
            }
            "tool.completed" | "tool.failed" => {
                // 可能在工具已开始后才接入，仍要显示收到的最终结果。
                let label = match self.active.iter().position(|op| {
                    (run.is_empty() || op.run == run) && op.call.as_deref() == Some(call)
                }) {
                    Some(i) => self.active.remove(i).label,
                    None => tool_label(e, (!call.is_empty()).then_some(call)),
                };
                if !call.is_empty() {
                    self.finished.insert((run.into(), call.into()));
                }
                let mut line = Line::from(if kind == "tool.completed" {
                    format!("✓ {label}").green()
                } else {
                    format!("✗ {label}").red()
                });
                if let Some(ms) = e["duration_ms"].as_u64() {
                    line.push_span(format!("  {ms} ms").dark_gray());
                }
                out.push(line);
            }
            _ => {}
        }
    }

    pub fn unconfirmed(&mut self, run: Option<&str>, out: &mut Vec<Line<'static>>) {
        self.active.retain(|op| {
            if run.is_some_and(|id| id != op.run) {
                return true;
            }
            out.push(format!("? {} · 结果未确认", op.label).yellow().into());
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interleaved_runs_keep_distinct_calls_and_results() {
        let mut ops = Operations::default();
        let mut out = vec![];
        for run in ["r1", "r2"] {
            ops.event(&json!({"type":"run.started","run_id":run}), &mut out);
            ops.event(&json!({"type":"tool.started","run_id":run,"call_id":"a","name":"fallback","display":{"label":run}}),&mut out);
        }
        assert_eq!(ops.labels().collect::<Vec<_>>(), ["r1", "r2"]);
        assert_eq!(out.len(), 2);
        let result = json!({"type":"tool.failed","run_id":"r2","call_id":"a","duration_ms":42});
        ops.event(&result, &mut out);
        ops.event(&result, &mut out);
        ops.event(
            &json!({"type":"run.finished","run_id":"r2","status":"done"}),
            &mut out,
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].to_string(), "✗ r2  42 ms");
        assert_eq!(out[2].spans[0].style.fg, Some(Color::Red));
        ops.event(
            &json!({"type":"tool.completed","run_id":"r1","call_id":"a"}),
            &mut out,
        );
        assert_eq!(out[3].to_string(), "✓ r1");
        assert_eq!(ops.labels().len(), 0);
    }

    #[test]
    fn standalone_failure_keeps_server_label() {
        let mut ops = Operations::default();
        let mut out = vec![];
        ops.event(
            &json!({"type":"tool.failed","call_id":"a","display":{"label":"查询日程"}}),
            &mut out,
        );
        assert_eq!(out[0].to_string(), "✗ 查询日程");
    }

    #[test]
    fn interrupted_run_never_reports_unfinished_tool_as_successful() {
        let mut ops = Operations::default();
        let mut out = vec![];
        ops.event(
            &json!({"type":"tool.started","run_id":"r","call_id":"a","name":"读取"}),
            &mut out,
        );
        ops.event(
            &json!({"type":"run.finished","run_id":"r","status":"interrupted"}),
            &mut out,
        );
        assert_eq!(out[0].to_string(), "? 读取 · 结果未确认");
        assert_eq!(ops.labels().len(), 0);
    }
}
