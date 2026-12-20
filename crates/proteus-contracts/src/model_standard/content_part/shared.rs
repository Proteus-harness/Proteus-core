//! One independently copy-on-write page per message. The session, admission
//! snapshot, checkpoint prefix and request can share heavy results without
//! pinning unrelated rows. Wire and journal formats are still bare arrays.
use super::{CanonicalPart, message_hash::Memo};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    ops::{Deref, DerefMut},
    sync::Arc,
};

#[derive(Clone, Debug, Default)]
pub struct MessageParts(Arc<Page>);

// A detached page never inherits a digest. The memo is deliberately absent
// from serde, equality and debug, and cannot be populated by a caller.
#[derive(Default)]
struct Page {
    parts: Vec<CanonicalPart>,
    digest: std::sync::OnceLock<Box<Memo>>,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.parts.fmt(f)
    }
}

impl Clone for Page {
    fn clone(&self) -> Self {
        Self {
            parts: self.parts.clone(),
            digest: Default::default(),
        }
    }
}

impl MessageParts {
    pub(super) fn memo(&self) -> &std::sync::OnceLock<Box<Memo>> {
        &self.0.digest
    }
}

impl From<Vec<CanonicalPart>> for MessageParts {
    fn from(parts: Vec<CanonicalPart>) -> Self {
        Self(Arc::new(Page {
            parts,
            digest: Default::default(),
        }))
    }
}
impl From<MessageParts> for Vec<CanonicalPart> {
    fn from(parts: MessageParts) -> Self {
        Arc::unwrap_or_clone(parts.0).parts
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
        &self.0.parts
    }
}
impl DerefMut for MessageParts {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let page = Arc::make_mut(&mut self.0);
        page.digest.take();
        &mut page.parts
    }
}
impl PartialEq for MessageParts {
    fn eq(&self, other: &Self) -> bool {
        // Do not shortcut on pointer equality: scores can be NaN.
        self.as_slice() == other.as_slice()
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
        self.as_slice().serialize(serializer)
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
