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
    pub usage: Option<Value>,
}

impl Live {
    fn step(&mut self, out: &Output, model: &Value) -> String {
        self.step.get_or_insert_with(||{
            let step=id("msg");
            out.emit("session.step.started",json!({"assistantMessageID":step,"model":model,"agent":"proteus","started":now()}));
            out.emit("session.step.first-token",json!({"assistantMessageID":step}));
            step
        }).clone()
    }

    fn end_text(&mut self, out: &Output) {
        if let Some(channel) = self.channel.take() {
            out.emit(&format!("session.{channel}.ended"),
                json!({"assistantMessageID":self.step,"ordinal":self.ordinal,"text":printable(&self.text)}));
            self.ordinal += 1;
            self.text.clear();
        }
    }

    /// Offsets are UTF-8 bytes. Only an overlapping suffix may be appended.
    fn text(
        &mut self,
        out: &Output,
        model: &Value,
        channel: &str,
        offset: Option<usize>,
        text: &str,
    ) {
        if self.channel.as_deref() != Some(channel) {
            if offset.is_some_and(|n| n > 0) {
                return;
            }
            self.end_text(out);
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
            self.text = text.to_owned();
            self.end_text(out);
        }
    }

    pub fn apply(&mut self, out: &Output, model: &Value, event: &Event) {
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
            Event::ToolCallRequested { call, .. } => {
                self.end_text(out);
                let step = self.step(out, model);
                let input = history::tool_input(&call.args);
                let id = call.id.to_string();
                out.emit(
                    "session.tool.input.started",
                    json!({"assistantMessageID":step,"id":id,"name":call.name}),
                );
                out.emit(
                    "session.tool.input.ended",
                    json!({"assistantMessageID":step,"id":id,"text":input.to_string()}),
                );
                out.emit(
                    "session.tool.called",
                    json!({"assistantMessageID":step,"id":id,"input":input,"executed":true}),
                );
            }
            Event::ToolFinished { result } => {
                let step = self.step(out, model);
                let content = json!([{"type":"text","text":printable(&result.output)}]);
                let mut body = json!({"assistantMessageID":step,"id":result.call_id.to_string(),"content":content,"executed":true});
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

    pub fn finish(&mut self, out: &Output, model: &Value, message: Option<&str>) {
        if let Some(text) = message.filter(|text| !text.is_empty()) {
            self.text(out, model, "text", None, text)
        }
        self.end_text(out);
        if let Some(step) = self.step.take() {
            out.emit("session.step.streamed", json!({"assistantMessageID":step}));
            out.emit(
                "session.step.ended",
                json!({"assistantMessageID":step,"finish":"stop","rawFinish":"stop",
                "cost":0,"tokens":self.usage.clone().unwrap_or_else(||tokens(0,0))}),
            );
        }
        self.ordinal = 0;
    }
}
