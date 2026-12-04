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
        let mut terminal_recorded = false;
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
            let mut event = match item {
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
            match &mut event {
                ModelStreamEvent::Response { response } => {
                    if let Err(error) =
                        progress.reconcile_response(response).and_then(|_| {
                            progress.validate_response(response)
                        })
                    {
                        let error = anyhow!("model protocol error: {error}");
                        let failure = progress.attach_to_failure(
                            crate::model_standard::ModelFailure::from_error(&error),
                        );
                        let failure = record_failure(&recorder, exchange_id, failure).await?;
                        Err(anyhow::Error::new(failure))?;
                    }
                    recorder
                        .model_response_recorded(exchange_id, response)
                        .await?;
                    terminal_recorded = true;
                    yield event;
                    break;
                }
                ModelStreamEvent::Error { failure } => {
                    let failure = progress.attach_to_failure(failure.clone());
                    let failure = record_failure(&recorder, exchange_id, failure).await?;
                    terminal_recorded = true;
                    yield ModelStreamEvent::Error { failure };
                    break;
                }
                ModelStreamEvent::MessageCompleted { message } => {
                    let accepted = progress.accept(message.clone());
                    if let Err(error) = &accepted {
                        let failure = progress.attach_to_failure(
                            crate::model_standard::ModelFailure::other(format!(
                                "model protocol error: {error}"
                            )),
                        );
                        let failure = record_failure(&recorder, exchange_id, failure).await?;
                        Err(anyhow::Error::new(failure))?;
                    }
                    if accepted? {
                        recorder.model_stream_event_recorded(exchange_id, &event).await?;
                        yield event;
                    }
                }
                _ => yield event,
            }
        }
        if !terminal_recorded {
            let message = "model stream ended without Response event".to_owned();
            let failure = progress.attach_to_failure(
                crate::model_standard::ModelFailure::other(message),
            );
            let failure = record_failure(&recorder, exchange_id, failure).await?;
            Err(anyhow::Error::new(failure))?;
        }
    }))
}
