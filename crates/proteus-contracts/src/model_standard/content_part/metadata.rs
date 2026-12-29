//! Message metadata with cheap clones. A JSON object always owns a full map
//! node, about 640 bytes even for one key, and a long chat keeps thousands of
//! archived rows whose only metadata is a digest. Wire and journal formats are
//! still the plain JSON value.
use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock, Weak},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;

use crate::contracts::HISTORY_REF_KEY;

/// Reads as a [`Value`]. Absent metadata is `Value::Null` and owns no memory.
#[derive(Clone, Default)]
pub struct MessageMetadata(Option<Arc<Repr>>);

enum Repr {
    /// `{HISTORY_REF_KEY: "<sha256 in lowercase hex>"}` and nothing else. The
    /// JSON form exists only for a reader that asks for it.
    HistoryRef([u8; 32], OnceLock<Box<Value>>),
    Json(Value),
}

static NULL: Value = Value::Null;

// A weak handle cannot keep the JSON alive or allow its allocation to be
// reused. DerefMut uses Arc::get_mut, so even a sole owner must detach while
// a memo observes this representation. Never compare bare, unpinned addresses.
#[derive(Clone)]
pub(super) struct Identity(Option<Weak<Repr>>);

impl Identity {
    pub(super) fn matches(&self, current: &MessageMetadata) -> bool {
        match (&self.0, &current.0) {
            (None, None) => true,
            (Some(saved), Some(now)) => std::ptr::eq(saved.as_ptr(), Arc::as_ptr(now)),
            _ => false,
        }
    }
}

impl MessageMetadata {
    pub(super) fn identity(&self) -> Identity {
        Identity(self.0.as_ref().map(Arc::downgrade))
    }

    pub fn is_null(&self) -> bool {
        match self.0.as_deref() {
            None => true,
            Some(Repr::HistoryRef(..)) => false,
            Some(Repr::Json(value)) => value.is_null(),
        }
    }

    /// Whether the row only refers to an archived message. Unlike a lookup
    /// through the JSON value, this never builds one.
    pub fn is_history_ref(&self) -> bool {
        match self.0.as_deref() {
            None => false,
            Some(Repr::HistoryRef(..)) => true,
            Some(Repr::Json(value)) => value.get(HISTORY_REF_KEY).is_some(),
        }
    }

    /// Build the compact single-key representation directly. This only
    /// constructs metadata: the receiving host still checks every reference
    /// against the immutable prefix for the current invocation.
    pub fn from_history_digest(digest: [u8; 32]) -> Self {
        Self(Some(Arc::new(Repr::HistoryRef(digest, OnceLock::new()))))
    }

    /// Digest of a reference that carries nothing else.
    pub fn history_ref_digest(&self) -> Option<&[u8; 32]> {
        match self.0.as_deref() {
            Some(Repr::HistoryRef(digest, _)) => Some(digest),
            _ => None,
        }
    }

    pub fn into_value(self) -> Value {
        match self.0.map(Arc::try_unwrap) {
            None => Value::Null,
            Some(Ok(repr)) => repr.into_value(),
            Some(Err(shared)) => shared.value().clone(),
        }
    }
}

impl Repr {
    fn value(&self) -> &Value {
        match self {
            Self::HistoryRef(digest, json) => json.get_or_init(|| Box::new(reference(digest))),
            Self::Json(value) => value,
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::HistoryRef(digest, json) => {
                json.into_inner().map_or_else(|| reference(&digest), |v| *v)
            }
            Self::Json(value) => value,
        }
    }
}

fn reference(digest: &[u8; 32]) -> Value {
    serde_json::json!({ (HISTORY_REF_KEY): hex(digest) })
}

pub(crate) fn hex(digest: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(64);
    for &byte in digest {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    text
}

/// Accepts exactly what [`hex`] writes, so that the text round-trips.
fn parse_reference(value: &Value) -> Option<[u8; 32]> {
    let object = value.as_object().filter(|object| object.len() == 1)?;
    let text = object.get(HISTORY_REF_KEY)?.as_str()?.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let mut digest = [0; 32];
    for (out, pair) in digest.iter_mut().zip(text.chunks_exact(2)) {
        *out = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(digest)
}

impl From<Value> for MessageMetadata {
    fn from(value: Value) -> Self {
        if value.is_null() {
            return Self(None);
        }
        match parse_reference(&value) {
            Some(digest) => Self::from_history_digest(digest),
            None => Self(Some(Arc::new(Repr::Json(value)))),
        }
    }
}

impl Deref for MessageMetadata {
    type Target = Value;

    fn deref(&self) -> &Value {
        self.0.as_deref().map_or(&NULL, Repr::value)
    }
}

impl DerefMut for MessageMetadata {
    fn deref_mut(&mut self) -> &mut Value {
        let unique = self
            .0
            .as_mut()
            .and_then(Arc::get_mut)
            .is_some_and(|repr| matches!(repr, Repr::Json(_)));
        if !unique {
            let value = std::mem::take(self).into_value();
            self.0 = Some(Arc::new(Repr::Json(value)));
        }
        match self.0.as_mut().and_then(Arc::get_mut) {
            Some(Repr::Json(value)) => value,
            _ => unreachable!("metadata was just made unique JSON"),
        }
    }
}

impl PartialEq for MessageMetadata {
    fn eq(&self, other: &Self) -> bool {
        match (self.history_ref_digest(), other.history_ref_digest()) {
            (Some(left), Some(right)) => left == right,
            _ => **self == **other,
        }
    }
}

impl PartialEq<Value> for MessageMetadata {
    fn eq(&self, other: &Value) -> bool {
        **self == *other
    }
}

impl std::fmt::Debug for MessageMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.history_ref_digest() {
            Some(digest) => reference(digest).fmt(f),
            None => (**self).fmt(f),
        }
    }
}

impl Serialize for MessageMetadata {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.history_ref_digest() {
            Some(digest) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(HISTORY_REF_KEY, &hex(digest))?;
                map.end()
            }
            None => (**self).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for MessageMetadata {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_references_serialize_like_the_original_without_materializing_a_map() {
        for chunk in 0..8 {
            let digest = std::array::from_fn(|i| (chunk * 32 + i) as u8);
            let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            let json = json!({ (HISTORY_REF_KEY): expected });
            let reference = MessageMetadata::from_history_digest(digest);
            assert_eq!(reference, MessageMetadata::from(json.clone()));
            assert_eq!(
                serde_json::to_vec(&reference).unwrap(),
                serde_json::to_vec(&json).unwrap()
            );
            assert!(
                matches!(reference.0.as_deref(), Some(Repr::HistoryRef(_, value)) if value.get().is_none())
            );
            assert_eq!(reference.into_value(), json);
        }
    }

    #[test]
    fn every_value_keeps_its_exact_json_and_equality() {
        let digest = "0123456789abcdef".repeat(4);
        let values = [
            Value::Null,
            json!({}),
            json!({"value": -0.0, "z": [1, "x"], "a": null}),
            json!({ (HISTORY_REF_KEY): digest }),
            // None of these may be normalized to the compact form.
            json!({ (HISTORY_REF_KEY): digest.to_uppercase() }),
            json!({ (HISTORY_REF_KEY): "ref" }),
            json!({ (HISTORY_REF_KEY): digest, "extra": 1 }),
            json!({ "other": digest }),
        ];
        for (i, value) in values.iter().enumerate() {
            let text = serde_json::to_string(value).unwrap();
            let metadata: MessageMetadata = serde_json::from_str(&text).unwrap();
            assert_eq!(serde_json::to_string(&metadata).unwrap(), text);
            assert_eq!(serde_json::to_value(&metadata).unwrap(), *value);
            assert_eq!(format!("{metadata:?}"), format!("{value:?}"));
            assert_eq!(metadata.is_null(), value.is_null());
            assert_eq!(
                metadata.is_history_ref(),
                value.get(HISTORY_REF_KEY).is_some()
            );
            assert_eq!(metadata.history_ref_digest().is_some(), i == 3);
            assert_eq!(metadata, *value);
            for (j, other) in values.iter().enumerate() {
                assert_eq!(metadata == MessageMetadata::from(other.clone()), i == j);
            }
            assert_eq!(metadata.clone().into_value(), *value);
            assert_eq!(metadata.into_value(), *value);
        }
    }

    #[test]
    fn edits_are_copy_on_write_and_references_stay_compact() {
        let value = json!({ (HISTORY_REF_KEY): "ab".repeat(32) });
        let original = MessageMetadata::from(value.clone());
        let mut edited = original.clone();
        assert!(original.is_history_ref() && original == edited);
        assert!(
            matches!(original.0.as_deref(), Some(Repr::HistoryRef(_, json)) if json.get().is_none())
        );

        edited["extra"] = json!(1);
        assert_eq!(original, value);
        assert_eq!(edited["extra"], 1);
        assert_eq!(edited[HISTORY_REF_KEY], value[HISTORY_REF_KEY]);
        assert!(edited.history_ref_digest().is_none() && edited.is_history_ref());

        let mut empty = MessageMetadata::default();
        empty["created"] = json!(true);
        assert_eq!(empty, json!({"created": true}));
    }
}
