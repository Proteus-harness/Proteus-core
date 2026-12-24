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
    largest_cached_json: usize,
}

impl Default for HistoryDecodeCache {
    fn default() -> Self {
        Self {
            messages: HashMap::new(),
            remaining: MAX_CACHED_BYTES,
            largest_cached_json: 0,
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
        let len = json.len();
        // A key longer than any admitted row cannot hit. This also avoids
        // hashing large uncached rows after smaller rows consume the budget.
        if len <= self.largest_cached_json
            && let Some(message) = self.messages.get(json)
        {
            return Ok(message.clone());
        }
        let message: CanonicalMessage = serde_json::from_str(json)?;
        if len <= self.remaining && self.messages.len() < MAX_CACHED_MESSAGES {
            self.remaining -= len;
            self.largest_cached_json = self.largest_cached_json.max(len);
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
    fn oversized_rows_remain_decodable_without_displacing_cache_entries() {
        let make = |size| {
            let row = CanonicalMessage::text(MessageRole::User, "x".repeat(size));
            (serde_json::to_string(&row).unwrap(), row)
        };
        let overhead = make(0).0.len();
        let (boundary, row) = make(MAX_CACHED_BYTES - overhead);
        assert_eq!(boundary.len(), MAX_CACHED_BYTES);
        let mut cache = HistoryDecodeCache::default();
        assert_eq!(cache.message(&boundary).unwrap(), row);
        assert_eq!(cache.remaining, 0);
        let (oversized, row) = make(MAX_CACHED_BYTES - overhead + 1);
        assert_eq!(oversized.len(), MAX_CACHED_BYTES + 1);
        assert_eq!(cache.message(&oversized).unwrap(), row);
        assert!(cache.messages.contains_key(boundary.as_str()));
        assert!(!cache.messages.contains_key(oversized.as_str()));
    }

    #[test]
    fn budget_misses_do_not_raise_the_largest_admitted_row() {
        let make = |byte: char, size| {
            let row = CanonicalMessage::text(MessageRole::User, byte.to_string().repeat(size));
            (serde_json::to_string(&row).unwrap(), row)
        };
        let (first, first_row) = make('a', 768 * 1024);
        let (second, second_row) = make('b', 768 * 1024);
        let (small, small_row) = make('c', 10);
        let (outlier, outlier_row) = make('d', 1024 * 1024);
        let mut cache = HistoryDecodeCache::default();
        assert_eq!(cache.message(&first).unwrap(), first_row);
        assert_eq!(cache.message(&second).unwrap(), second_row);
        assert_eq!(cache.message(&small).unwrap(), small_row);
        let largest = first.len().max(second.len());
        let remaining = cache.remaining;
        assert!(remaining < outlier.len() && outlier.len() < MAX_CACHED_BYTES);
        assert_eq!(cache.message(&outlier).unwrap(), outlier_row);
        assert_eq!(cache.largest_cached_json, largest);
        assert_eq!(cache.remaining, remaining);
        assert_eq!(cache.messages.len(), 3);
        assert_eq!(cache.message(&second).unwrap(), second_row);
    }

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
