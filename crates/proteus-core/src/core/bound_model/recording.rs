//! Validate and journal model progress before publishing it downstream.
use super::{
    CompletedMessageProgress, ExchangeId, ExecutionRecorder, ModelEventStream, ModelStreamEvent,
    Result, anyhow, model_cancelled, model_timeout, record_failure, wait_for_deadline,
};
use crate::model_standard::ModelFailure;
use futures_util::{FutureExt, StreamExt};
use std::{borrow::Cow, sync::Arc};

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
                    let rejected = reject(
                        &recorder, exchange_id, progress, ModelFailure::from_error(&model_cancelled()),
                    );
                    return rejected.await?;
                }
                Next::Deadline => {
                    drop(stream);
                    let error = model_timeout(model_timeout_ms);
                    let failure = ModelFailure::from_error(&error);
                    return reject(&recorder, exchange_id, progress, failure).await?;
                }
            };
            let Some(item) = item else {
                drop(stream);
                let failure = ModelFailure::other("model stream ended without Response event");
                return reject(&recorder, exchange_id, progress, failure).await?;
            };
            let event = match item {
                Ok(event) => event,
                Err(error) => {
                    drop(stream);
                    let failure = ModelFailure::from_error(&error);
                    return reject(&recorder, exchange_id, progress, failure).await?;
                }
            };
            match event {
                ModelStreamEvent::Response { mut response } => {
                    // A terminal response no longer needs provider state.
                    // Release it even if validation or durable recording fails.
                    drop(stream);
                    if let Err(error) = progress.reconcile_response(&mut response) {
                        // Only accepted progress belongs to a failed exchange.
                        drop(response);
                        let error = anyhow!("model protocol error: {error}");
                        let failure = ModelFailure::from_error(&error);
                        return reject(&recorder, exchange_id, progress, failure).await?;
                    }
                    // The reconciled response now owns the accepted prefix.
                    // Release its scratch copy and request indexes before journaling.
                    drop(progress);
                    recorder
                        .model_response_recorded(exchange_id, &response)
                        .await?;
                    yield ModelStreamEvent::Response { response };
                    return;
                }
                ModelStreamEvent::Error { failure } => {
                    drop(stream);
                    let failure = progress.attach_to_failure(failure);
                    let failure = record_failure(&recorder, exchange_id, failure).await?;
                    yield ModelStreamEvent::Error { failure };
                    return;
                }
                ModelStreamEvent::MessageCompleted { message } => {
                    match progress.accept(Cow::Borrowed(&message)) {
                        Ok(true) => {
                            let event = ModelStreamEvent::MessageCompleted { message };
                            recorder.model_stream_event_recorded(exchange_id, &event).await?;
                            yield event;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            drop(stream);
                            let failure =
                                ModelFailure::other(format!("model protocol error: {error}"));
                            return reject(&recorder, exchange_id, progress, failure).await?;
                        }
                    }
                }
                event => yield event,
            }
        }
    }))
}

// A rejected stream returns its accepted prefix as a typed error, unless the
// journal write itself fails. Explicit error events are still yielded as events.
fn reject(
    recorder: &Arc<dyn ExecutionRecorder>,
    exchange_id: ExchangeId,
    progress: CompletedMessageProgress,
    failure: ModelFailure,
) -> impl Future<Output = Result<()>> + '_ {
    record_failure(recorder, exchange_id, progress.attach_to_failure(failure))
        .map(|recorded| Err(anyhow::Error::new(recorded?)))
}
