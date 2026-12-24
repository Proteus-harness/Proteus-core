//! Root-owned read capability. No session lookup or cross-thread access.
use crate::contracts::{ConversationReader, ConversationSnapshot};
use crate::model_standard::CanonicalMessage;
use anyhow::Result;
use async_trait::async_trait;
use proteus_contracts::app_protocol::AppContextHistorySummary;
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

    /// A context map needs counts, not its own copy of the conversation.
    pub(crate) async fn context_history_summary(&self) -> Result<AppContextHistorySummary> {
        self.project_history(crate::core::summarize_context_history)
            .await
    }

    /// Project the admitted history without copying unneeded canonical fields.
    pub(crate) async fn project_history<T: Send + 'static>(
        &self,
        project: impl FnOnce(&[CanonicalMessage]) -> T + Send + 'static,
    ) -> Result<T> {
        match history_read(
            &self.session.history,
            &self.session.history_resident,
            &self.session.cold_history_read,
        )
        .await
        {
            HistoryRead::Resident(history) => {
                if history.is_empty() {
                    return Ok(project(&[]));
                }
                // Arc snapshot preserves the chosen revision, without holding
                // the live history mutex during projection or cloning bodies.
                let snapshot = Arc::clone(&history);
                drop(history);
                Ok(tokio::task::spawn_blocking(move || project(&snapshot)).await?)
            }
            HistoryRead::Cold(admission) => {
                project_pinned_conversation(
                    self.session.session_store.clone(),
                    admission,
                    move |snapshot| project(&snapshot.messages),
                )
                .await
            }
        }
    }
}

impl super::SessionState {
    /// Bind only this session's read state, without retaining runtime services.
    pub(super) fn conversation_reader(&self) -> TurnConversation {
        TurnConversation {
            history: self.history.clone(),
            cold_history_read: self.cold_history_read.clone(),
            owned_history_read: self.owned_history_read.clone(),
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
    owned_history_read: Arc<Mutex<()>>,
    resident: Arc<AtomicBool>,
    revision: Arc<std::sync::atomic::AtomicU64>,
    store: Option<crate::core::SessionStore>,
    context: Arc<Mutex<crate::core::model_context::ModelContextState>>,
}

pub(super) enum HistoryRead<'a> {
    Resident(MutexGuard<'a, Arc<Vec<CanonicalMessage>>>),
    Cold(OwnedMutexGuard<()>),
}

pub(super) enum OwnedHistoryRead<'a> {
    Resident(
        MutexGuard<'a, Arc<Vec<CanonicalMessage>>>,
        OwnedMutexGuard<()>,
    ),
    Cold(OwnedMutexGuard<()>),
}

pub(super) async fn owned_history_read<'a>(
    history: &'a super::ResidentHistory,
    resident: &AtomicBool,
    cold_gate: &Arc<Mutex<()>>,
    owned_gate: &Arc<Mutex<()>>,
) -> OwnedHistoryRead<'a> {
    loop {
        if resident.load(Ordering::SeqCst) {
            let admission = owned_gate.clone().lock_owned().await;
            let rows = history.lock().await;
            if resident.load(Ordering::SeqCst) {
                return OwnedHistoryRead::Resident(rows, admission);
            }
        }
        // Never occupy the owned-copy slot while waiting on a cold reader.
        // If the source became resident, retry admission for that generation.
        if let HistoryRead::Cold(admission) = history_read(history, resident, cold_gate).await {
            return OwnedHistoryRead::Cold(admission);
        }
    }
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
    project_pinned_conversation(store, admission, std::convert::identity).await
}

async fn project_pinned_conversation<T: Send + 'static>(
    store: Option<crate::core::SessionStore>,
    admission: OwnedMutexGuard<()>,
    project: impl FnOnce(ConversationSnapshot) -> T + Send + 'static,
) -> Result<T> {
    let store = store.ok_or_else(|| anyhow::anyhow!("nonresident history has no session store"))?;
    tokio::task::spawn_blocking(move || {
        // A disconnected reader cannot prematurely release the decode slot.
        let _admission = admission;
        store.conversation_snapshot().map(project)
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
        let (messages, admission) = match owned_history_read(
            &self.history,
            &self.resident,
            &self.cold_history_read,
            &self.owned_history_read,
        )
        .await
        {
            OwnedHistoryRead::Resident(rows, admission) => (rows, admission),
            OwnedHistoryRead::Cold(admission) => {
                return read_pinned_conversation(self.store.clone(), admission).await;
            }
        };
        let context = self.context.lock().await;
        // Do not duplicate resident history while a store revision is pending or fails.
        let stored_revision = match &self.store {
            Some(store) => Some(store.history_revision().await?),
            None => None,
        };
        let revision = stored_revision
            .unwrap_or_else(|| self.revision.load(std::sync::atomic::Ordering::SeqCst));
        let model_context = context.snapshot();
        if messages.is_empty() {
            return Ok(ConversationSnapshot {
                messages: Vec::new(),
                revision,
                model_context,
            });
        }
        // Preserve the read's history, context and revision as one snapshot,
        // but don't hold either state lock while copying canonical bodies.
        let snapshot = Arc::clone(&messages);
        drop(context);
        drop(messages);
        Ok(tokio::task::spawn_blocking(move || {
            let _admission = admission;
            ConversationSnapshot {
                messages: snapshot.to_vec(),
                revision,
                model_context,
            }
        })
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{AgentRuntime, AppConfig},
        model_standard::{CanonicalMessage, MessageRole},
    };

    #[tokio::test]
    async fn resident_context_summary_preserves_history_and_matches_structural_read() {
        let workspace = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::builder(AppConfig::default(), workspace.path().into())
            .with_module_catalog(crate::test_support::module_catalog())
            .build()
            .unwrap();
        let mut user = CanonicalMessage::text(MessageRole::User, "prompt");
        user.metadata =
            serde_json::json!({"nested": ["unicode 🦀", "a".repeat(512 * 1024)]}).into();
        let rows = Arc::new(vec![
            user,
            CanonicalMessage::text(MessageRole::Assistant, "answer"),
        ]);
        *runtime.session.history.lock().await = Arc::clone(&rows);

        let summary = runtime.context_history_summary().await.unwrap();
        let baseline = crate::core::summarize_context_history(&runtime.history().await.unwrap());
        assert_eq!(summary, baseline);
        assert_eq!(summary.messages, 2);
        assert_eq!(summary.user_messages, 1);
        assert_eq!(summary.assistant_messages, 1);
        assert!(Arc::ptr_eq(&*runtime.session.history.lock().await, &rows));
    }
}
