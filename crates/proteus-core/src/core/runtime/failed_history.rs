use std::borrow::Cow;

use anyhow::Result;

use crate::{
    contracts::WorkflowFailure,
    domain::{AgentOutput, TurnId},
    model_standard::CanonicalMessage,
};

use super::{
    AgentRuntime, prepare_failed_history_update,
    steering::{SteeringDeliveryRecord, weave_deliveries_into_failed_history},
};

impl AgentRuntime {
    pub(super) async fn fail_turn_with_progress(
        &self,
        turn_id: TurnId,
        turn_error: anyhow::Error,
        history: &[CanonicalMessage],
        current_user: &CanonicalMessage,
        deliveries: &[SteeringDeliveryRecord],
    ) -> Result<AgentOutput> {
        // Only delivered steering needs an early refresh for deduplication.
        // The history update and settlement already reconcile committed progress.
        if !deliveries.is_empty()
            && let Some(store) = &self.session.session_store
        {
            let (committed, _) = store
                .committed_history(self.session.thread_id, turn_id)
                .await?;
            super::history::refresh_committed_history(
                &mut *self.session.history.lock().await,
                committed,
            )?;
        }
        let progress = turn_error
            .downcast_ref::<WorkflowFailure>()
            .and_then(|failure| failure.history.as_ref());
        let Some(progress) = progress else {
            return self
                .fail_turn_preserving_steering(turn_id, turn_error, deliveries)
                .await;
        };

        let persist = async {
            let mut progress = Cow::Borrowed(progress);
            let allowed = if deliveries.is_empty() {
                Default::default()
            } else {
                weave_deliveries_into_failed_history(progress.to_mut(), deliveries)?
            };
            let update = prepare_failed_history_update(
                history,
                current_user,
                &progress.new_messages,
                progress.history_replacement.as_deref(),
                &progress.compactions,
                &allowed,
            )?;
            self.commit_history_update(turn_id, update, &progress.compactions, true)
                .await
        }
        .await;
        match persist {
            Ok(()) => Err(turn_error),
            Err(error) => {
                self.fail_turn_preserving_steering(
                    turn_id,
                    turn_error.context(format!("failed to persist workflow progress: {error:#}")),
                    deliveries,
                )
                .await
            }
        }
    }

    pub(super) async fn fail_turn_preserving_steering(
        &self,
        turn_id: TurnId,
        turn_error: anyhow::Error,
        deliveries: &[SteeringDeliveryRecord],
    ) -> Result<AgentOutput> {
        if let Err(persist_error) = self
            .persist_failed_steering_messages(turn_id, deliveries)
            .await
        {
            return Err(anyhow::anyhow!(
                "{turn_error:#}; additionally failed to persist delivered steering messages: {persist_error:#}"
            ));
        }
        Err(turn_error)
    }

    async fn persist_failed_steering_messages(
        &self,
        turn_id: TurnId,
        deliveries: &[SteeringDeliveryRecord],
    ) -> Result<()> {
        if deliveries.is_empty() {
            return Ok(());
        }
        let mut history = self.session.history.lock().await;
        let messages = deliveries
            .iter()
            .map(|delivery| &delivery.message)
            .filter(|message| !history.iter().any(|stored| stored.id == message.id))
            .cloned()
            .collect::<Vec<_>>();
        if messages.is_empty() {
            return Ok(());
        }
        if let Some(store) = &self.session.session_store {
            store
                .append_history(self.session.thread_id, Some(turn_id), &messages)
                .await?;
        }
        history.extend(messages);
        self.session
            .history_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}
