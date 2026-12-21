use super::{CanonicalMessage, HistoryMutated, HistoryMutationFields};
use serde_json::value::RawValue;
use std::collections::HashMap;

const MAX_CACHED_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHED_MESSAGES: usize = 4096;

/// Reuse exact message decodes during one journal replay. The caller still
/// authenticates each stored payload and validates every record in sequence.
pub struct HistoryDecodeCache {
    messages: HashMap<Box<str>, CanonicalMessage>,
    remaining: usize,
}

impl Default for HistoryDecodeCache {
    fn default() -> Self {
        Self {
            messages: HashMap::new(),
            remaining: MAX_CACHED_BYTES,
        }
    }
}

impl HistoryDecodeCache {
    pub fn decode(&mut self, bytes: &[u8]) -> serde_json::Result<HistoryMutated> {
        let fields: HistoryMutationFields<Vec<&RawValue>> = serde_json::from_slice(bytes)?;
        fields.decode_messages(|messages| {
            messages
                .into_iter()
                .map(|message| self.message(message.get()))
                .collect()
        })
    }

    fn message(&mut self, json: &str) -> serde_json::Result<CanonicalMessage> {
        if let Some(message) = self.messages.get(json) {
            return Ok(message.clone());
        }
        let message: CanonicalMessage = serde_json::from_str(json)?;
        if json.len() <= self.remaining && self.messages.len() < MAX_CACHED_MESSAGES {
            self.remaining -= json.len();
            self.messages.insert(json.into(), message.clone());
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model_standard::MessageRole, storage::journal::HistoryMutationKind};

    #[test]
    fn repeated_messages_are_reused_by_exact_bytes() {
        let message = CanonicalMessage::text(MessageRole::User, "same identity".to_owned());
        let mut mutation = HistoryMutated {
            previous_revision: 1,
            new_revision: 2,
            mutation: HistoryMutationKind::Checkpoint,
            messages: vec![message.clone(), message],
            compaction: None,
            tool_results: Vec::new(),
        };
        let mut cache = HistoryDecodeCache::default();
        let bytes = serde_json::to_vec(&mutation).unwrap();
        assert_eq!(cache.decode(&bytes).unwrap(), mutation);
        assert_eq!(cache.messages.len(), 1);

        mutation.messages[1].metadata = serde_json::json!({"changed": true}).into();
        let bytes = serde_json::to_vec(&mutation).unwrap();
        assert_eq!(cache.decode(&bytes).unwrap(), mutation);
        assert_eq!(cache.messages.len(), 2);
        let mut malformed = serde_json::to_value(&mutation).unwrap();
        malformed["messages"][1]["role"] = serde_json::json!("invalid");
        assert!(
            cache
                .decode(&serde_json::to_vec(&malformed).unwrap())
                .is_err()
        );
    }
}
