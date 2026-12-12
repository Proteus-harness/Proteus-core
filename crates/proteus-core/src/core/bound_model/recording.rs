//! Validate and journal model progress before publishing it downstream.
use super::{
    CompletedMessageProgress, ExchangeId, ExecutionRecorder, ModelEventStream, ModelStreamEvent,
    Result, anyhow, model_cancelled, model_timeout, record_failure, wait_for_deadline,
};
use futures_util::StreamExt;
use std::sync::Arc;

// This stream accepts each completed message once, and validates/reconciles
// the terminal response against those same immutable completed messages.
pub(super) struct RecordedModelStream(ModelEventStream);

impl RecordedModelStream {
    pub(super) fn into_inner(self) -> ModelEventStream {
        self.0
    }
}

pub(super) fn bound_recording_stream(
    mut stream: ModelEventStream,
    mut progress: CompletedMessageProgress,
    recorder: Arc<dyn ExecutionRecorder>,
    exchange_id: ExchangeId,
    cancellation: crate::contracts::CancellationToken,
    deadline: Option<tokio::time::Instant>,
    model_timeout_ms: u64,
) -> RecordedModelStream {
    RecordedModelStream(Box::pin(async_stream::try_stream! {
        loop {
            enum Next {
                Item(Option<Result<ModelStreamEvent>>),
                Cancelled,
                Deadline,
            }
            let next = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Next::Cancelled,
                _ = wait_for_deadline(deadline), if deadline.is_some() => Next::Deadline,
                item = stream.next() => Next::Item(item),
            };
            let item = match next {
                Next::Item(item) => item,
                Next::Cancelled => {
                    drop(stream);
                    let failure = progress.attach_to_failure(crate::model_standard::ModelFailure::from_error(&model_cancelled()));
                    Err(anyhow::Error::new(record_failure(&recorder, exchange_id, failure).await?))?;
                    unreachable!();
                },
                Next::Deadline => {
                    drop(stream);
                    let error = model_timeout(model_timeout_ms);
                    let failure = progress.attach_to_failure(
                        crate::model_standard::ModelFailure::from_error(&error),
                    );
                    let failure = record_failure(&recorder, exchange_id, failure).await?;
                    Err(anyhow::Error::new(failure))?;
                    unreachable!();
                }
            };
            let Some(item) = item else {
                break;
            };
            let event = match item {
                Ok(event) => event,
                Err(error) => {
                    let failure = progress.attach_to_failure(
                        crate::model_standard::ModelFailure::from_error(&error),
                    );
                    let failure = record_failure(&recorder, exchange_id, failure).await?;
                    Err(anyhow::Error::new(failure))?;
                    unreachable!();
                }
            };
            match event {
                ModelStreamEvent::Response { mut response } => {
                    if let Err(error) = progress.reconcile_response(&mut response) {
                        // Only accepted progress belongs to a failed exchange.
                        drop(response);
                        let error = anyhow!("model protocol error: {error}");
                        let failure = progress.attach_to_failure(
                            crate::model_standard::ModelFailure::from_error(&error),
                        );
                        let failure = record_failure(&recorder, exchange_id, failure).await?;
                        Err(anyhow::Error::new(failure))?;
                        unreachable!();
                    }
                    // The reconciled response now owns the accepted prefix.
                    // Release its scratch copy and request indexes before journaling.
                    drop(progress);
                    recorder
                        .model_response_recorded(exchange_id, &response)
                        .await?;
                    // Readers need not poll again after a recorded terminal event.
                    drop(stream);
                    yield ModelStreamEvent::Response { response };
                    return;
                }
                ModelStreamEvent::Error { failure } => {
                    let failure = progress.attach_to_failure(failure);
                    let failure = record_failure(&recorder, exchange_id, failure).await?;
                    drop(stream);
                    yield ModelStreamEvent::Error { failure };
                    return;
                }
                ModelStreamEvent::MessageCompleted { message } => {
                    match progress.accept(message.clone()) {
                        Ok(true) => {
                            let event = ModelStreamEvent::MessageCompleted { message };
                            recorder.model_stream_event_recorded(exchange_id, &event).await?;
                            yield event;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            let failure = progress.attach_to_failure(
                                crate::model_standard::ModelFailure::other(format!(
                                    "model protocol error: {error}"
                                )),
                            );
                            let failure = record_failure(&recorder, exchange_id, failure).await?;
                            Err(anyhow::Error::new(failure))?;
                            unreachable!();
                        }
                    }
                }
                event => yield event,
            }
        }
        let failure = progress.attach_to_failure(
            crate::model_standard::ModelFailure::other("model stream ended without Response event"),
        );
        let failure = record_failure(&recorder, exchange_id, failure).await?;
        Err(anyhow::Error::new(failure))?;
    }))
}
