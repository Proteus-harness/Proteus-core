use anyhow::Result;

use super::AppServerHandle;
use crate::{
    contracts::{ConversationSnapshot, ConversationView},
    domain::SessionId,
};

/// Stamp Core's producer metadata identically regardless of the snapshot's source.
pub(super) fn project_view(
    session_id: SessionId,
    snapshot: ConversationSnapshot,
) -> ConversationView {
    ConversationView::new(session_id, env!("CARGO_PKG_VERSION"), snapshot)
}

impl AppServerHandle {
    pub async fn conversation_view(&self) -> Result<ConversationView> {
        Ok(project_view(
            self.session_id(),
            self.runtime.conversation_snapshot().await?,
        ))
    }
}
