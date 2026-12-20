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
struct Page {
    body: Body,
    digest: OnceLock<Box<Memo>>,
}

// Keep the common case the size of the original Vec. Only Deref needs a
// stable address for a loaded page, tied to the lifetime of this Arc<Page>.
enum Body {
    Resident(Vec<CanonicalPart>),
    Stored(Box<Stored>),
}

struct Stored {
    record: Arc<Record>,
    loaded: OnceLock<Vec<CanonicalPart>>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            body: Body::Resident(Vec::new()),
            digest: OnceLock::new(),
        }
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
        Self {
            body: Body::Resident(match &self.body {
                Body::Resident(parts) => parts.clone(),
                Body::Stored(stored) => stored
                    .loaded
                    .get()
                    .cloned()
                    .unwrap_or_else(|| stored.record.load()),
            }),
            digest: Default::default(),
        }
    }
}

impl MessageParts {
    pub(super) fn memo(&self) -> &OnceLock<Box<Memo>> {
        &self.0.digest
    }

    pub(super) fn stored(record: Arc<Record>, digest: Box<Memo>) -> Self {
        Self(Arc::new(Page {
            body: Body::Stored(Box::new(Stored {
                record,
                loaded: OnceLock::new(),
            })),
            digest: OnceLock::from(digest),
        }))
    }

    pub(super) fn record(&self) -> Option<&Arc<Record>> {
        match &self.0.body {
            Body::Resident(_) => None,
            Body::Stored(stored) => Some(&stored.record),
        }
    }

    /// True when no decoded copy is retained. Never reads the backing file.
    pub fn is_cold(&self) -> bool {
        matches!(&self.0.body, Body::Stored(stored) if stored.loaded.get().is_none())
    }

    /// Byte length of a stored singleton text or a plain successful tool
    /// result (no content, error or metadata). No other payload qualifies.
    /// `for_each_binding` distinguishes the two without a disk read.
    pub fn stored_plain_body_bytes(&self) -> Option<usize> {
        self.record()?.plain_body_bytes()
    }

    pub fn len(&self) -> usize {
        match &self.0.body {
            Body::Resident(parts) => parts.len(),
            Body::Stored(stored) => stored.record.bindings.len(),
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
        match &self.0.body {
            Body::Resident(parts) => {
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
            Body::Stored(stored) => {
                for binding in &stored.record.bindings {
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
        Ok(match &self.0.body {
            Body::Resident(parts) => Cow::Borrowed(parts),
            Body::Stored(stored) => match stored.loaded.get() {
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
        Self(Arc::new(Page {
            body: Body::Resident(parts),
            digest: Default::default(),
        }))
    }
}
impl From<MessageParts> for Vec<CanonicalPart> {
    fn from(parts: MessageParts) -> Self {
        match Arc::unwrap_or_clone(parts.0).body {
            Body::Resident(parts) => parts,
            Body::Stored(stored) => stored
                .loaded
                .into_inner()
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
        match &self.0.body {
            Body::Resident(parts) => parts,
            Body::Stored(stored) => stored.loaded.get_or_init(|| stored.record.load()),
        }
    }
}
impl DerefMut for MessageParts {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let page = Arc::make_mut(&mut self.0);
        page.digest.take();
        if let Body::Stored(stored) = &mut page.body {
            page.body =
                Body::Resident(stored.loaded.take().unwrap_or_else(|| stored.record.load()));
        }
        let Body::Resident(parts) = &mut page.body else {
            unreachable!()
        };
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
        self.len() == other.len() && self.with_parts(|a| other.with_parts(|b| a == b))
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
        Vec::deserialize(deserializer).map(Self::from)
    }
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
