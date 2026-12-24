use std::{borrow::Cow, collections::HashMap};

use anyhow::Result;

use crate::{
    contracts::WorkflowFailure,
    domain::{AgentOutput, TurnId},
    model_standard::CanonicalMessage,
};

use super::{
    AgentRuntime,
    history::prepare_progress,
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
        if !deliveries.is_empty() {
            self.session.refresh_failed_turn(turn_id).await?;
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
            let update = prepare_progress(history, current_user, &progress, &allowed)?;
            self.commit_history_update(turn_id, update, true).await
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
        let messages = missing_delivered_messages(&history, deliveries);
        if messages.is_empty() {
            return Ok(());
        }
        if let Some(store) = &self.session.session_store {
            store
                .append_history(self.session.thread_id, Some(turn_id), &messages)
                .await?;
        }
        std::sync::Arc::make_mut(&mut *history).extend(messages);
        self.session
            .history_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

fn missing_delivered_messages(
    history: &[CanonicalMessage],
    deliveries: &[SteeringDeliveryRecord],
) -> Vec<CanonicalMessage> {
    let delivered = deliveries.iter().map(|delivery| &delivery.message);
    // A failed turn only reconciles inputs delivered to that turn; already
    // persisted inputs are usually near the end of the resident history.
    let newest_first = history.iter().rev();
    if deliveries.len() < 8 || history.len() < 256 {
        return delivered
            .filter(|message| !newest_first.clone().any(|stored| stored.id == message.id))
            .cloned()
            .collect();
    }

    // Failed turns can retain many delivered inputs with a long resident history.
    // Index only delivery IDs, so a long history costs one pass, not one per input.
    let mut persisted: HashMap<_, _> = delivered
        .clone()
        .map(|message| (&message.id, false))
        .collect();
    let mut remaining = persisted.len();
    for stored in newest_first {
        if let Some(seen) = persisted.get_mut(&stored.id)
            && !*seen
        {
            *seen = true;
            remaining -= 1;
            if remaining == 0 {
                return Vec::new();
            }
        }
    }
    delivered
        .filter(|message| !persisted[&message.id])
        .cloned()
        .collect()
}
