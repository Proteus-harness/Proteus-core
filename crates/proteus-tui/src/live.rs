//! Translate the ordered display stream. A step lives until a terminal
//! Core execution state arrives, even across several tool calls.
use crate::{
    events::{Output, error, id, now, tokens},
    history,
    text::printable,
};
use proteus_contracts::domain::Event;
use serde_json::{Value, json};

#[derive(Default)]
pub struct Live {
    step: Option<String>,
    channel: Option<String>,
    text: String,
    ordinal: usize,
    /// The terminal event identifies the child, not its caller.
    parents: std::collections::HashMap<String, String>,
    pub usage: Option<Value>,
}

impl Live {
    fn step(&mut self, out: &Output, model: &dyn Fn() -> Value) -> String {
        self.step.get_or_insert_with(||{
            // The model is part of step.started, not of every display delta.
            let model = model();
            let step=id("msg");
            out.emit("session.step.started",json!({"assistantMessageID":step,"model":model,"agent":"proteus","started":now()}));
            out.emit("session.step.first-token",json!({"assistantMessageID":step}));
            step
        }).clone()
    }

    fn end_text(&mut self, out: &Output, completed: Option<&str>) {
        if let Some(channel) = self.channel.take() {
            let raw = if let Some(raw) = completed {
                // The completion event already owns the final text.
                self.text = String::new();
                raw
            } else {
                &self.text
            };
            out.emit(&format!("session.{channel}.ended"),
                json!({"assistantMessageID":self.step,"ordinal":self.ordinal,"text":printable(raw)}));
            self.ordinal += 1;
            self.text.clear();
        }
    }

    /// Offsets are UTF-8 bytes. Only an overlapping suffix may be appended.
    fn text(
        &mut self,
        out: &Output,
        model: &dyn Fn() -> Value,
        channel: &str,
        offset: Option<usize>,
        text: &str,
    ) {
        if self.channel.as_deref() != Some(channel) {
            if offset.is_some_and(|n| n > 0) {
                return;
            }
            self.end_text(out, None);
            let step = self.step(out, model);
            self.channel = Some(channel.to_owned());
            out.emit(
                &format!("session.{channel}.started"),
                json!({"assistantMessageID":step,"ordinal":self.ordinal}),
            );
        }
        if let Some(offset) = offset {
            let Some(seen) = self.text.get(offset..) else {
                return;
            };
            let Some(delta) = text.strip_prefix(seen) else {
                return;
            };
            if delta.is_empty() {
                return;
            }
            self.text.push_str(delta);
            out.emit(&format!("session.{channel}.delta"),
                json!({"assistantMessageID":self.step,"ordinal":self.ordinal,"delta":printable(delta)}));
        } else {
            self.end_text(out, Some(text));
        }
    }

    pub fn apply(&mut self, out: &Output, model: &dyn Fn() -> Value, event: &Event) {
        match event {
            Event::AssistantTextDelta { text, offset, .. } => {
                self.text(out, model, "text", Some(*offset), text)
            }
            Event::AssistantMessageCompleted { text, .. } => {
                self.text(out, model, "text", None, text)
            }
            Event::AssistantReasoningTextDelta { text, offset, .. } => {
                self.text(out, model, "reasoning", Some(*offset), text)
            }
            Event::AssistantReasoningMessageCompleted { text, .. } => {
                self.text(out, model, "reasoning", None, text)
            }
            Event::ToolCallRequested {
                call,
                parent_call_id,
            } => {
                self.end_text(out, None);
                let step = self.step(out, model);
                let input = history::tool_input(&call.args);
                let id = call.id.to_string();
                let name = if crate::children::launch(&call.name) {
                    "task"
                } else {
                    &call.name
                };
                out.emit(
                    "session.tool.input.started",
                    json!({"assistantMessageID":step,"id":id,"name":name}),
                );
                out.emit(
                    "session.tool.input.ended",
                    json!({"assistantMessageID":step,"id":id,"text":input.to_string()}),
                );
                let mut body =
                    json!({"assistantMessageID":step,"id":id,"input":null,"executed":true});
                body["input"] = input;
                out.emit("session.tool.called", body);
                if let Some(parent) = parent_call_id {
                    out.emit(
                        "session.tool.progress",
                        json!({"assistantMessageID":step, "id":id,
                        "metadata":history::parent_metadata(parent)}),
                    );
                    self.parents.insert(id, parent.clone());
                }
            }
            Event::ToolFinished { result } => {
                let step = self.step(out, model);
                let text = printable(&result.output);
                let mut body = json!({"assistantMessageID":step,"id":result.call_id.to_string(),
                    "content":[{"type":"text","text":null}],"executed":true});
                body["content"][0]["text"] = Value::String(text);
                if let Some(parent) = self.parents.remove(&result.call_id) {
                    body["metadata"] = history::parent_metadata(&parent);
                }
                if let Some(binding) = crate::children::binding(&result.metadata)
                    && let Some(id) = out.children.remember(
                        &out.id,
                        binding,
                        crate::children::description(&result.metadata),
                    )
                {
                    body["metadata"]["sessionID"] = json!(id);
                }
                if result.ok {
                    out.emit("session.tool.success", body);
                } else {
                    body["error"] = error(result.error.as_deref().unwrap_or("Ошибка инструмента"));
                    out.emit("session.tool.failed", body);
                }
            }
            Event::TokenUsageUpdated { usage } => {
                let count = if let Some(actual) = &usage.actual {
                    let mut count = tokens(actual.input_tokens.into(), actual.output_tokens.into());
                    count["reasoning"] = json!(actual.reasoning_output_tokens.unwrap_or(0));
                    count["cache"]["read"] = json!(actual.cached_input_tokens.unwrap_or(0));
                    count["cache"]["write"] =
                        json!(actual.cache_creation_input_tokens.unwrap_or(0));
                    count
                } else {
                    tokens(usage.estimated_input_tokens.into(), 0)
                };
                self.usage = Some(count.clone());
                out.emit("session.usage.updated", json!({"tokens":count,"cost":0}));
            }
            _ => {}
        }
    }

    pub fn finish(&mut self, out: &Output, model: &dyn Fn() -> Value, message: Option<&str>) {
        if let Some(text) = message.filter(|text| !text.is_empty()) {
            self.text(out, model, "text", None, text)
        }
        self.end_text(out, None);
        if let Some(step) = self.step.take() {
            out.emit("session.step.streamed", json!({"assistantMessageID":step}));
            out.emit(
                "session.step.ended",
                json!({"assistantMessageID":step,"finish":"stop","rawFinish":"stop",
                "cost":0,"tokens":self.usage.clone().unwrap_or_else(||tokens(0,0))}),
            );
        }
        self.ordinal = 0;
        self.parents.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::{ToolCall, ToolResult};

    #[test]
    fn interleaved_results_keep_their_own_parent_during_delivery() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(32);
        let out = Output {
            children: Default::default(),
            id: "demo".into(),
            location: Value::Null,
            tx,
            sequence: Default::default(),
        };
        let mut live = Live::default();
        for (child, parent) in [("a", Some("left")), ("root", None), ("b", Some("right"))] {
            live.apply(
                &out,
                &|| Value::Null,
                &Event::ToolCallRequested {
                    call: ToolCall::new(child, "read_file", json!({"path":"notes"})),
                    parent_call_id: parent.map(str::to_owned),
                },
            );
        }
        for result in [
            ToolResult::error("b".into(), "missing"),
            ToolResult::ok("root".into(), "unrelated"),
            ToolResult::ok("a".into(), "ok"),
        ] {
            live.apply(&out, &|| Value::Null, &Event::ToolFinished { result });
        }
        let mut observed = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            let item: Value =
                serde_json::from_slice(bytes.strip_prefix(b"data: ").unwrap()).unwrap();
            if matches!(
                item["type"].as_str(),
                Some("session.tool.progress" | "session.tool.success" | "session.tool.failed")
            ) {
                let data = &item["data"];
                observed.push((
                    data["id"].as_str().unwrap().to_owned(),
                    data["metadata"]["proteus"]["parentCallId"].clone(),
                ));
            }
        }
        assert_eq!(
            observed,
            vec![
                ("a".into(), json!("left")),
                ("b".into(), json!("right")),
                ("b".into(), json!("right")),
                ("root".into(), Value::Null),
                ("a".into(), json!("left"))
            ]
        );
        assert!(live.parents.is_empty());
    }
}
