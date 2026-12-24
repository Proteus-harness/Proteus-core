//! Approximate logical bytes retained by one delivery, not allocator, wire or RSS bytes.
//! Never serialize or clone for admission. Unknown or costly-to-walk shapes use one full window.
use std::mem::size_of_val;

use serde_json::Value;

use crate::{
    domain::ToolCall,
    model_standard::{
        CanonicalMessage, CanonicalModelResponse, CanonicalPart, ContentPart, ModelFailure,
    },
};

pub(super) fn message(message: &CanonicalMessage, limit: usize) -> usize {
    measured(limit, |b| b.message(message))
}

pub(super) fn response(response: &CanonicalModelResponse, limit: usize) -> usize {
    measured(limit, |b| {
        b.add(size_of_val(response));
        b.messages(&response.messages);
        for call in &response.tool_calls {
            if b.left == 0 {
                break;
            }
            b.call(call);
        }
        b.json(&response.provider_metadata, 0);
    })
}

pub(super) fn failure(failure: &ModelFailure, limit: usize) -> usize {
    measured(limit, |b| {
        b.add(size_of_val(failure));
        b.add(failure.message.len());
        b.messages(&failure.completed_messages);
    })
}

fn measured(limit: usize, visit: impl FnOnce(&mut Budget)) -> usize {
    let mut b = Budget {
        left: limit,
        visits: 4096,
    };
    visit(&mut b);
    limit - b.left
}

struct Budget {
    left: usize,
    // Shared across the entire frame, not reset per message, part, or JSON value.
    visits: usize,
}

impl Budget {
    fn add(&mut self, n: usize) {
        self.left = self.left.saturating_sub(n);
    }

    fn enter(&mut self, bytes: usize) -> bool {
        if self.visits == 0 {
            self.left = 0;
        }
        if self.left == 0 {
            return false;
        }
        self.visits -= 1;
        self.add(bytes);
        self.left != 0
    }

    fn messages(&mut self, messages: &[CanonicalMessage]) {
        for msg in messages {
            if self.left == 0 {
                break;
            }
            self.message(msg);
        }
    }

    fn message(&mut self, msg: &CanonicalMessage) {
        if !self.enter(size_of_val(msg)) {
            return;
        }
        self.add(msg.name.as_ref().map_or(0, String::len));
        self.add(msg.tool_call_id.as_ref().map_or(0, String::len));
        // A shared digest: walking its JSON form would allocate one per row.
        if msg.metadata.history_ref_digest().is_none() {
            self.json(&msg.metadata, 0);
        }
        // Weigh the frame without pinning decoded parts in its shared
        // message owner. A cold page stays cold after admission.
        msg.parts.with_parts(|parts| self.parts(parts));
    }

    fn parts(&mut self, parts: &[CanonicalPart]) {
        for part in parts {
            if !self.enter(size_of_val(part)) {
                break;
            }
            match &part.payload {
                ContentPart::Text { text } | ContentPart::ReasoningSummary { text } => {
                    self.add(text.len())
                }
                ContentPart::Reasoning { text, signature } => {
                    self.add(text.len());
                    self.add(signature.as_ref().map_or(0, String::len));
                }
                ContentPart::FileRef { path, content } => {
                    self.add(path.as_os_str().len());
                    self.add(content.as_ref().map_or(0, String::len));
                }
                ContentPart::Image { image } => {
                    self.add(image.id.len());
                    self.add(image.name.len());
                    self.add(image.mime_type.len());
                    self.add(image.path.as_os_str().len());
                }
                ContentPart::Context { chunk } => {
                    self.add(chunk.source.len());
                    self.add(chunk.content.len());
                    self.add(chunk.path.as_ref().map_or(0, |p| p.as_os_str().len()));
                    self.json(&chunk.metadata, 0);
                }
                ContentPart::Patch { patch } => self.add(patch.content.len()),
                ContentPart::ToolCall { call } => self.call(call),
                ContentPart::Opaque { format, data } => {
                    self.add(format.len());
                    self.json(data, 0);
                }
                _ => self.left = 0,
            }
        }
    }

    fn call(&mut self, call: &ToolCall) {
        if self.enter(size_of_val(call)) {
            self.add(call.id.len());
            self.add(call.name.len());
            self.add(call.raw_arguments.as_ref().map_or(0, String::len));
            self.json(&call.args, 0);
        }
    }

    fn json(&mut self, value: &Value, depth: usize) {
        if depth >= 32 {
            self.left = 0;
            return;
        }
        if !self.enter(size_of_val(value)) {
            return;
        }
        match value {
            Value::String(s) => self.add(s.len()),
            Value::Array(items) => {
                for item in items {
                    if self.left == 0 {
                        break;
                    }
                    self.json(item, depth + 1);
                }
            }
            Value::Object(fields) => {
                for (key, item) in fields {
                    if self.left == 0 {
                        break;
                    }
                    self.add(key.len());
                    self.json(item, depth + 1);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_standard::MessageRole;

    #[test]
    fn measuring_a_cold_message_preserves_its_storage_residency() {
        use crate::model_standard::HistoryPages;

        let mut rows = [CanonicalMessage::text(
            MessageRole::Assistant,
            "歴史".repeat(512 * 1024),
        )];
        let limit = 16 * 1024 * 1024;
        let expected = message(&rows[0], limit);
        let pages = HistoryPages::default();
        assert!(pages.evict(&mut rows).unwrap() > 0);
        assert!(rows[0].parts.is_cold());
        assert_eq!(message(&rows[0], limit), expected);
        assert!(rows[0].parts.is_cold());
    }

    #[test]
    fn ordinary_text_and_metadata_charge_their_bytes_without_taking_the_whole_window() {
        let small = CanonicalMessage::text(MessageRole::Assistant, "a")
            .with_metadata(serde_json::json!({"provider": "x"}));
        let larger = CanonicalMessage::text(MessageRole::Assistant, "abc")
            .with_metadata(serde_json::json!({"provider": "xyz"}));
        assert_eq!(message(&larger, 4096) - message(&small, 4096), 4);
        assert_eq!(message(&larger, 2), 2);
        assert_eq!(message(&larger, 0), 0);
    }
}
