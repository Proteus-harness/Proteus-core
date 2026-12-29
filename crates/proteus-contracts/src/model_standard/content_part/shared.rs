//! One independently copy-on-write page per message. The session, admission
//! snapshot, checkpoint prefix and request can share heavy results without
//! pinning unrelated rows. Wire and journal formats are still bare arrays.
use super::{CanonicalPart, ContentPart, PartId, message_hash::Memo, pages::Record};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    borrow::Cow,
    io,
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock},
};

#[derive(Clone, Default)]
pub struct MessageParts(Arc<Page>);

// A detached page never inherits a digest. The memo is deliberately absent
// from serde, equality and debug, and cannot be populated by a caller.
enum Page {
    Resident(Vec<CanonicalPart>, OnceLock<Box<Memo>>),
    Stored(Stored),
}

struct Stored {
    record: Arc<Record>,
    // The usual memo lives in the immutable record. Only a re-cooled copy
    // with a changed envelope needs a different memo for the same body.
    override_memo: Option<Box<Memo>>,
    loaded: OnceLock<Box<Vec<CanonicalPart>>>,
}

impl Default for Page {
    fn default() -> Self {
        Self::Resident(Vec::new(), OnceLock::new())
    }
}

impl std::fmt::Debug for MessageParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.view() {
            Ok(parts) => f.debug_tuple("MessageParts").field(&parts).finish(),
            Err(_) => f.write_str("MessageParts(<unreadable>)"),
        }
    }
}

impl Clone for Page {
    fn clone(&self) -> Self {
        let parts = match self {
            Self::Resident(parts, _) => parts.clone(),
            Self::Stored(stored) => stored
                .loaded
                .get()
                .map(|v| v.as_ref().clone())
                .unwrap_or_else(|| stored.record.load()),
        };
        Self::Resident(parts, OnceLock::new())
    }
}

impl MessageParts {
    pub(super) fn memo(&self) -> Option<&Memo> {
        match self.0.as_ref() {
            Page::Resident(_, memo) => memo.get().map(Box::as_ref),
            Page::Stored(stored) => Some(
                stored
                    .override_memo
                    .as_deref()
                    .unwrap_or(&stored.record.memo),
            ),
        }
    }

    pub(super) fn remember_memo(&self, memo: Memo) {
        if let Page::Resident(_, cell) = self.0.as_ref() {
            let _ = cell.set(Box::new(memo));
        }
    }

    pub(super) fn stored(record: Arc<Record>, override_memo: Option<Box<Memo>>) -> Self {
        Self(Arc::new(Page::Stored(Stored {
            record,
            override_memo,
            loaded: OnceLock::new(),
        })))
    }

    pub(super) fn record(&self) -> Option<&Arc<Record>> {
        match self.0.as_ref() {
            Page::Resident(_, _) => None,
            Page::Stored(stored) => Some(&stored.record),
        }
    }

    /// True when no decoded copy is retained. Never reads the backing file.
    pub fn is_cold(&self) -> bool {
        matches!(self.0.as_ref(), Page::Stored(stored) if stored.loaded.get().is_none())
    }

    /// Byte length of a stored singleton text or a plain successful tool
    /// result (no content, error or metadata). No other payload qualifies.
    /// `for_each_binding` distinguishes the two without a disk read.
    pub fn stored_plain_body_bytes(&self) -> Option<usize> {
        self.record()?.plain_body_bytes()
    }

    pub fn len(&self) -> usize {
        match self.0.as_ref() {
            Page::Resident(parts, _) => parts.len(),
            Page::Stored(stored) => stored.record.bindings().len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Visit every part in order, even those without a call or result. The
    /// compact resident index lets checkpoint validation avoid loading bodies.
    pub fn for_each_binding<'a>(
        &'a self,
        mut visit: impl FnMut(PartId, Option<&'a str>, Option<&'a str>),
    ) {
        match self.0.as_ref() {
            Page::Resident(parts, _) => {
                for part in parts {
                    match &part.payload {
                        ContentPart::ToolCall { call } => visit(part.part_id, Some(&call.id), None),
                        ContentPart::ToolResult { result } => {
                            visit(part.part_id, None, Some(&result.call_id))
                        }
                        _ => visit(part.part_id, None, None),
                    }
                }
            }
            Page::Stored(stored) => {
                for binding in stored.record.bindings() {
                    visit(
                        binding.id,
                        binding.call.as_deref(),
                        binding.result.as_deref(),
                    );
                }
            }
        }
    }

    fn view(&self) -> io::Result<Cow<'_, [CanonicalPart]>> {
        Ok(match self.0.as_ref() {
            Page::Resident(parts, _) => Cow::Borrowed(parts),
            Page::Stored(stored) => match stored.loaded.get() {
                Some(parts) => Cow::Borrowed(parts),
                None => Cow::Owned(stored.record.read()?),
            },
        })
    }

    /// Borrow the row for this call only. Unlike Deref, a cold read does not
    /// pin its decoded body. Like Deref, fails loudly on loss of backing data.
    pub fn with_parts<T>(&self, f: impl FnOnce(&[CanonicalPart]) -> T) -> T {
        f(&self.view().expect("cannot read immutable history page"))
    }
}

impl From<Vec<CanonicalPart>> for MessageParts {
    fn from(parts: Vec<CanonicalPart>) -> Self {
        Self(Arc::new(Page::Resident(parts, OnceLock::new())))
    }
}
impl From<MessageParts> for Vec<CanonicalPart> {
    fn from(parts: MessageParts) -> Self {
        match Arc::unwrap_or_clone(parts.0) {
            Page::Resident(parts, _) => parts,
            Page::Stored(stored) => stored
                .loaded
                .into_inner()
                .map(|v| *v)
                .unwrap_or_else(|| stored.record.load()),
        }
    }
}
impl FromIterator<CanonicalPart> for MessageParts {
    fn from_iter<I: IntoIterator<Item = CanonicalPart>>(iter: I) -> Self {
        Vec::from_iter(iter).into()
    }
}
impl Deref for MessageParts {
    type Target = Vec<CanonicalPart>;
    fn deref(&self) -> &Self::Target {
        match self.0.as_ref() {
            Page::Resident(parts, _) => parts,
            Page::Stored(stored) => stored.loaded.get_or_init(|| Box::new(stored.record.load())),
        }
    }
}
impl DerefMut for MessageParts {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let page = Arc::make_mut(&mut self.0);
        if let Page::Stored(stored) = page {
            let parts = stored
                .loaded
                .take()
                .map(|v| *v)
                .unwrap_or_else(|| stored.record.load());
            *page = Page::Resident(parts, OnceLock::new());
        }
        let Page::Resident(parts, digest) = page else {
            unreachable!()
        };
        digest.take();
        parts
    }
}
impl PartialEq for MessageParts {
    fn eq(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.record(), other.record())
            && Arc::ptr_eq(a, b)
        {
            return a.reflexive;
        }
        if Arc::ptr_eq(&self.0, &other.0)
            && let Page::Resident(parts, _) = self.0.as_ref()
        {
            // Cloned prefixes share the resident allocation. Only skip
            // byte comparisons for variants whose fields have total equality.
            return parts.iter().all(same_resident_part);
        }
        self.len() == other.len() && self.with_parts(|a| other.with_parts(|b| a == b))
    }
}

fn same_resident_part(part: &CanonicalPart) -> bool {
    fn equal_to_itself(_: impl Eq) -> bool {
        true
    }
    let CanonicalPart {
        part_id,
        provenance,
        scope,
        payload,
    } = part;
    let header = (part_id, provenance, scope);
    match payload {
        ContentPart::Text { text } | ContentPart::ReasoningSummary { text } => {
            equal_to_itself((header, text))
        }
        ContentPart::Reasoning { text, signature } => equal_to_itself((header, text, signature)),
        ContentPart::Opaque { format, data } => equal_to_itself((header, format, data)),
        // Typed scores may contain NaN even when both references are identical.
        _ => PartialEq::eq(part, part),
    }
}

impl IntoIterator for MessageParts {
    type Item = CanonicalPart;
    type IntoIter = std::vec::IntoIter<CanonicalPart>;
    fn into_iter(self) -> Self::IntoIter {
        Vec::from(self).into_iter()
    }
}
impl<'a> IntoIterator for &'a MessageParts {
    type Item = &'a CanonicalPart;
    type IntoIter = std::slice::Iter<'a, CanonicalPart>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a> IntoIterator for &'a mut MessageParts {
    type Item = &'a mut CanonicalPart;
    type IntoIter = std::slice::IterMut<'a, CanonicalPart>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
impl Serialize for MessageParts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.view()
            .map_err(serde::ser::Error::custom)?
            .as_ref()
            .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for MessageParts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Parts;

        impl<'de> serde::de::Visitor<'de> for Parts {
            type Value = MessageParts;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<MessageParts, A::Error> {
                // JSON streams have no length hint. A Vec grown from zero reserves
                // four large CanonicalParts even for the common single-part row.
                // Wait for the first part, then bound preallocation as serde does.
                let Some(first) = seq.next_element::<CanonicalPart>()? else {
                    return Ok(MessageParts::default());
                };
                let limit = (1024 * 1024) / size_of::<CanonicalPart>();
                let remaining = seq.size_hint().unwrap_or(0).min(limit - 1);
                let mut parts = Vec::with_capacity(remaining + 1);
                parts.push(first);
                while let Some(part) = seq.next_element()? {
                    parts.push(part);
                }
                Ok(parts.into())
            }
        }

        deserializer.deserialize_seq(Parts)
    }
}

#[cfg(test)]
#[test]
fn shared_resident_equality_preserves_out_of_page_and_copy_on_write_edits() {
    use super::{CanonicalMessage, MessageRole, PartScope};
    use crate::domain::{
        ContextChunk, FileSearchResult, HostedToolActivity, HostedToolStatus, ToolContent,
        ToolResult,
    };
    use serde_json::json;

    let rows = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Text {
                text: "some text".repeat(8192),
            },
            ContentPart::Reasoning {
                text: "thinking".into(),
                signature: Some("sign".into()),
            },
            ContentPart::ReasoningSummary {
                text: "summary".into(),
            },
            ContentPart::ToolResult {
                result: ToolResult::ok("read".into(), "body".repeat(1024))
                    .with_metadata(json!({"float": -0.0}))
                    .with_content(vec![ToolContent::Json {
                        value: json!({"ratio":0.5}),
                    }]),
            },
            ContentPart::Opaque {
                format: "preview".into(),
                data: json!({"unknown":[0,1,2]}),
            },
        ],
    );
    let mut copy = rows.clone();
    assert_eq!(rows, copy);
    assert!(Arc::ptr_eq(&rows.parts.0, &copy.parts.0));
    copy.name = Some("new envelope".into());
    assert_ne!(rows, copy);
    copy.name = rows.name.clone();
    copy.parts[0].scope = PartScope::Trace;
    assert_eq!(rows.id, copy.id);
    assert!(!Arc::ptr_eq(&rows.parts.0, &copy.parts.0));
    assert_ne!(rows, copy);
    let mut mixed = rows.clone();
    mixed.parts.push(CanonicalPart::new(
        super::PartProvenance::ContextBuilder,
        PartScope::Conversation,
        ContentPart::Context {
            chunk: ContextChunk::new("fixture", "plain context").with_score(f32::NAN),
        },
    ));
    assert!(Arc::ptr_eq(&mixed.parts.0, &mixed.clone().parts.0));
    assert_ne!(mixed, mixed.clone());

    for score in [0.25, -0.0, f64::INFINITY, f64::NAN] {
        let mut nested = rows.clone();
        nested.parts.push(CanonicalPart::new(
            super::PartProvenance::Model,
            PartScope::Conversation,
            ContentPart::HostedToolActivity {
                activity: HostedToolActivity::FileSearch {
                    id: "search".into(),
                    status: HostedToolStatus::Completed,
                    queries: vec!["query".into()],
                    results: vec![FileSearchResult::new(
                        "file",
                        None,
                        Some(score),
                        None,
                        json!({}),
                    )],
                },
            },
        ));
        let twin = nested.clone();
        assert!(Arc::ptr_eq(&nested.parts.0, &twin.parts.0));
        assert_eq!(nested == twin, !score.is_nan());
    }
}

#[cfg(test)]
#[test]
fn a_cold_body_fits_the_resident_page_and_thaws_only_on_deref() {
    use super::{CanonicalMessage, HistoryPages, MessageRole};
    assert_eq!(
        std::mem::size_of::<Page>(),
        std::mem::size_of::<(Vec<CanonicalPart>, OnceLock<Box<Memo>>)>()
    );
    let pages = HistoryPages::default();
    let mut rows = [CanonicalMessage::text(
        MessageRole::User,
        "x".repeat(2 * 1024 * 1024 + 1),
    )];
    pages.evict(&mut rows).unwrap();
    let parts = &rows[0].parts;
    let mut edit = parts.clone();
    assert!(parts.is_cold());
    parts.with_parts(|v| assert_eq!(v.len(), 1));
    edit.clear();
    assert!(parts.is_cold());
    assert_eq!(parts.as_slice().len(), 1);
    assert!(!parts.is_cold());
    let mut edit = parts.clone();
    edit.clear();
    let decoded: Vec<CanonicalPart> = rows.into_iter().next().unwrap().parts.into();
    assert_eq!(decoded.len(), 1);
}

#[cfg(test)]
#[test]
fn a_mutation_detaches_exactly_one_row_and_keeps_the_wire_array() {
    use super::{CanonicalMessage, ContentPart, MessageRole};
    let rows = [
        CanonicalMessage::text(MessageRole::User, "input"),
        CanonicalMessage::text(MessageRole::Assistant, "x".repeat(1 << 20)),
    ];
    let mut snapshot = rows.clone();
    assert!(Arc::ptr_eq(&rows[0].parts.0, &snapshot[0].parts.0));
    snapshot[0].parts[0].payload = ContentPart::Text {
        text: "edited".into(),
    };
    assert_eq!(rows[0].display_text(), "input");
    assert_eq!(snapshot[0].display_text(), "edited");
    assert!(Arc::ptr_eq(&rows[1].parts.0, &snapshot[1].parts.0));
    let wire = serde_json::to_value(&rows[0]).unwrap();
    assert!(wire["parts"].is_array());
    assert_eq!(
        serde_json::from_value::<CanonicalMessage>(wire).unwrap(),
        rows[0]
    );
}

#[cfg(test)]
#[test]
fn decoding_parts_keeps_singletons_tight_and_accepts_the_full_sequence() {
    use super::{CanonicalMessage, MessageRole};

    for count in [0, 1, 2, 9] {
        let row = CanonicalMessage::new(
            MessageRole::Assistant,
            (0..count)
                .map(|index| ContentPart::Text {
                    text: format!("строка {index} 🦀"),
                })
                .collect(),
        );
        let bytes = serde_json::to_vec(&row).unwrap();
        let value = serde_json::to_value(&row).unwrap();
        for decoded in [
            serde_json::from_slice::<CanonicalMessage>(&bytes).unwrap(),
            serde_json::from_value::<CanonicalMessage>(value).unwrap(),
        ] {
            assert_eq!(decoded, row);
            if count < 2 {
                assert_eq!(decoded.parts.capacity(), count);
            }
        }
    }
    let row = CanonicalMessage::text(MessageRole::User, "valid");
    let mut parts = serde_json::to_value(&row.parts).unwrap();
    parts.as_array_mut().unwrap().push(serde_json::Value::Null);
    assert!(serde_json::from_value::<MessageParts>(parts).is_err());
}
