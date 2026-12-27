use anyhow::Result;
use serde::{
    Serialize, Serializer,
    ser::{Error as _, SerializeSeq},
};

use super::AppServerHandle;
use crate::{
    contracts::{
        CONVERSATION_VIEW_SCHEMA_VERSION, ConversationSnapshot, ConversationView,
        ConversationViewProjection, ConversationViewSource, ModelContextObservation,
    },
    core::SessionStore,
    domain::SessionId,
    model_standard::CanonicalMessage,
};

/// Stamp Core's producer metadata identically regardless of the snapshot's source.
pub(super) fn project_view(
    session_id: SessionId,
    snapshot: ConversationSnapshot,
) -> ConversationView {
    ConversationView::new(session_id, env!("CARGO_PKG_VERSION"), snapshot)
}

// Both read paths write the same typed wire. Only the row owner differs.
#[derive(Serialize)]
struct WireView<'a, Messages> {
    schema_version: u32,
    source: ConversationViewSource,
    projection: ConversationViewProjection,
    conversation: Snapshot<'a, Messages>,
}

#[derive(Serialize)]
struct Snapshot<'a, Messages> {
    revision: u64,
    messages: Messages,
    model_context: &'a [ModelContextObservation],
}

/// Rebuild has already validated an owned snapshot. Allow the caller to
/// retire its canonical rows as they are encoded, without borrowing live state.
pub(super) fn rebuilt_view_body<Messages: Serialize>(
    view: ConversationView,
    own_messages: impl FnOnce(Vec<CanonicalMessage>) -> Messages,
) -> serde_json::Result<Vec<u8>> {
    // Keep the direct encoding for ordinary-sized rebuilds. A wide history
    // can have thousands of private decoded rows overlapping the wire buffer.
    if view.conversation.messages.len() < 512 {
        return serde_json::to_vec(&view);
    }
    let ConversationView {
        schema_version,
        source,
        projection,
        conversation,
    } = view;
    let ConversationSnapshot {
        revision,
        messages,
        model_context,
    } = conversation;
    serde_json::to_vec(&WireView {
        schema_version,
        source,
        projection,
        conversation: Snapshot {
            revision,
            messages: own_messages(messages),
            model_context: &model_context,
        },
    })
}

pub(super) fn cached_view_body(store: &SessionStore) -> Option<serde_json::Result<Vec<u8>>> {
    store.project_cached_conversation(|revision, model_context, visit| {
        // The cache exposes only a verified result, never a partial response.
        struct Rows<'a>(&'a dyn Fn(&mut dyn FnMut(CanonicalMessage)) -> Option<()>);
        impl Serialize for Rows<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut array = serializer.serialize_seq(None)?;
                let mut error = None;
                self.0(&mut |row| {
                    if error.is_none() {
                        error = array.serialize_element(&row).err();
                    }
                })
                .ok_or_else(|| S::Error::custom("incomplete cached conversation"))?;
                error.map_or_else(|| array.end(), Err)
            }
        }
        serde_json::to_vec(&WireView {
            schema_version: CONVERSATION_VIEW_SCHEMA_VERSION,
            source: ConversationViewSource {
                harness: "proteus".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                session_id: store.session_id(),
                revision,
            },
            projection: ConversationViewProjection::Conversation,
            conversation: Snapshot {
                revision,
                messages: Rows(visit),
                model_context,
            },
        })
    })
}

impl AppServerHandle {
    pub async fn conversation_view(&self) -> Result<ConversationView> {
        Ok(project_view(
            self.session_id(),
            self.runtime.conversation_snapshot().await?,
        ))
    }
}
