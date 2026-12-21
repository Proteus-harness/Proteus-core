//! Root-owned read capability. No session lookup or cross-thread access.
use crate::contracts::{ConversationReader, ConversationSnapshot};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard};

impl super::AgentRuntime {
    /// The same read capability used by conversation-bound module operations.
    /// This does not start/resume a turn or mutate durable history.
    pub async fn conversation_snapshot(&self) -> Result<ConversationSnapshot> {
        self.session.conversation_reader().read().await
    }
}

impl super::SessionState {
    /// Bind only this session's read state, without retaining runtime services.
    pub(super) fn conversation_reader(&self) -> TurnConversation {
        TurnConversation {
            history: self.history.clone(),
            cold_history_read: self.cold_history_read.clone(),
            resident: self.history_resident.clone(),
            revision: self.history_revision.clone(),
            store: self.session_store.clone(),
            context: self.model_context.clone(),
        }
    }
}

pub(super) struct TurnConversation {
    history: super::ResidentHistory,
    cold_history_read: Arc<Mutex<()>>,
    resident: Arc<AtomicBool>,
    revision: Arc<std::sync::atomic::AtomicU64>,
    store: Option<crate::core::SessionStore>,
    context: Arc<Mutex<crate::core::model_context::ModelContextState>>,
}

pub(super) enum HistoryRead<'a> {
    Resident(MutexGuard<'a, Arc<Vec<crate::model_standard::CanonicalMessage>>>),
    Cold(OwnedMutexGuard<()>),
}

pub(super) async fn history_read<'a>(
    history: &'a super::ResidentHistory,
    resident: &AtomicBool,
    cold_gate: &Arc<Mutex<()>>,
) -> HistoryRead<'a> {
    let rows = history.lock().await;
    if resident.load(Ordering::SeqCst) {
        return HistoryRead::Resident(rows);
    }
    drop(rows);
    // Preserve one expensive cold reader per session without stalling
    // the writer's live history. A waiting reader can find it resident now.
    let admission = cold_gate.clone().lock_owned().await;
    let rows = history.lock().await;
    if resident.load(Ordering::SeqCst) {
        HistoryRead::Resident(rows)
    } else {
        HistoryRead::Cold(admission)
    }
}

pub(super) async fn read_pinned_conversation(
    store: Option<crate::core::SessionStore>,
    admission: OwnedMutexGuard<()>,
) -> Result<ConversationSnapshot> {
    let store = store.ok_or_else(|| anyhow::anyhow!("nonresident history has no session store"))?;
    tokio::task::spawn_blocking(move || {
        // A disconnected reader cannot prematurely release the decode slot.
        let _admission = admission;
        store.conversation_snapshot()
    })
    .await?
}

#[async_trait]
impl ConversationReader for TurnConversation {
    async fn revision(&self) -> Result<u64> {
        let _history = self.history.lock().await;
        match &self.store {
            Some(store) => store.history_revision().await,
            None => Ok(self.revision.load(std::sync::atomic::Ordering::SeqCst)),
        }
    }

    async fn read(&self) -> Result<ConversationSnapshot> {
        // Use checkpoint lock order: history before context.
        let messages =
            match history_read(&self.history, &self.resident, &self.cold_history_read).await {
                HistoryRead::Resident(rows) => rows,
                HistoryRead::Cold(admission) => {
                    return read_pinned_conversation(self.store.clone(), admission).await;
                }
            };
        let context = self.context.lock().await;
        // Do not duplicate resident history while a store revision is pending or fails.
        let stored_revision = match &self.store {
            Some(store) => Some(store.history_revision().await?),
            None => None,
        };
        Ok(ConversationSnapshot {
            messages: messages.to_vec(),
            revision: stored_revision
                .unwrap_or_else(|| self.revision.load(std::sync::atomic::Ordering::SeqCst)),
            model_context: context.snapshot(),
        })
    }
}
