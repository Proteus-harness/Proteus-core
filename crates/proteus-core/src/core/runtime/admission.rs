//! Prepare user input once and reserve the steering state without making an
//! app-server admission mutex wait for terminal publication.
use super::{
    AgentRuntime, ExecutionAdmissionSnapshot, PreparedUserMessage, UserMessageReservation,
    UserMessageReservationAttempt,
};
use crate::{
    domain::Event,
    model_standard::{CanonicalMessage, MessageRole},
};
use anyhow::Result;

use super::images::ImageStore;

impl AgentRuntime {
    /// Atomically reserves an idle root session or appends to its bounded
    /// steering queue. App-server transports call this before spawning a turn,
    /// eliminating the race between the first and second `Send` commands.
    #[cfg(test)]
    pub(crate) async fn reserve_user_message(
        &self,
        text: String,
    ) -> Result<UserMessageReservation> {
        self.reserve_user_message_with_options(text, crate::domain::RunOptions::default())
            .await
    }

    pub(crate) async fn reserve_user_message_with_options(
        &self,
        input: impl Into<crate::domain::UserMessageInput>,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservation> {
        // Direct runtime calls keep their strict pre-reservation error contract.
        // App-server reserves first and validates on its owned execution task.
        self.validate_cached_resume().await?;
        let message = self.prepare_user_message(input, &options).await?;
        let snapshot = self
            .capture_execution_snapshot(options.permission_mode)
            .await;
        let reservation = self
            .session
            .steering
            .reserve_message_with_options(message, options)
            .await?;
        Ok(self
            .bind_user_message_reservation(reservation, snapshot)
            .await)
    }

    pub(crate) async fn prepare_user_message(
        &self,
        input: impl Into<crate::domain::UserMessageInput>,
        options: &crate::domain::RunOptions,
    ) -> Result<CanonicalMessage> {
        if let Some(intent) = &options.intent {
            anyhow::ensure!(
                !intent.is_empty()
                    && intent.len() <= 128
                    && intent
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c)),
                "invalid workflow intent name"
            );
        }
        let input = input.into();
        ImageStore::validate_input(&input)?;
        if input.images.is_empty() {
            return Ok(CanonicalMessage::text(MessageRole::User, input.text));
        }
        if let Some(store) = &self.session.session_store {
            let input = tokio::task::spawn_blocking(move || ImageStore::prepare_for_session(input))
                .await??;
            return ImageStore::admit_to_session(input, store).await;
        }
        let images = self.services.images.clone();
        tokio::task::spawn_blocking(move || images.admit(ImageStore::decode(input)?)).await?
    }

    pub(crate) async fn try_reserve_prepared_user_message(
        &self,
        message: impl Into<PreparedUserMessage>,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservationAttempt> {
        let snapshot = self
            .capture_execution_snapshot(options.permission_mode)
            .await;
        match self
            .session
            .steering
            .try_reserve_message_with_options(message.into(), options)?
        {
            UserMessageReservationAttempt::Ready(reservation) => {
                let reservation = self
                    .bind_user_message_reservation(reservation, snapshot)
                    .await;
                Ok(UserMessageReservationAttempt::Ready(reservation))
            }
            deferred => Ok(deferred),
        }
    }

    pub(crate) async fn wait_user_message_finalization(&self) {
        self.session.steering.wait_finalization().await;
    }

    #[cfg(test)]
    pub(crate) async fn wait_deferred_admission_for_test(&self) {
        self.session.steering.wait_deferred_admission().await;
    }

    async fn bind_user_message_reservation(
        &self,
        mut reservation: UserMessageReservation,
        snapshot: ExecutionAdmissionSnapshot,
    ) -> UserMessageReservation {
        match &mut reservation {
            UserMessageReservation::Start(reserved) => {
                reserved.snapshot =
                    Some(snapshot.with_config_snapshot(self.services.approval.as_ref()));
            }
            UserMessageReservation::Queued(receipt) => {
                self.emit_steering_queue_change(
                    receipt.active_turn_id,
                    Event::SteeringQueued {
                        message_id: receipt.message_id,
                        // The queue owns its copy. The reply needs only IDs and count.
                        text: std::mem::take(&mut receipt.text),
                        queued_count: receipt.queued_count,
                    },
                )
                .await
            }
        }
        reservation
    }
}
