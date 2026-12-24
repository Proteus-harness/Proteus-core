//! A workflow-scoped pump keeps model IO moving while the worker handles an
//! item (including an approval or a tool invocation). Only completed items cross
//! the workflow boundary; token presentation remains owned by BoundModel.
use std::num::NonZeroU32;

use anyhow::{Result, anyhow};
use futures_util::StreamExt;

mod weight;

use crate::resource_fifo::{Fifo, FifoError, Frame};

use crate::{
    contracts::{
        ExecutionContext, ModelCallOrigin, WorkflowModelStreamCursor, WorkflowModelStreamItem,
    },
    core::model_call_scope::with_model_call_origin,
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ModelFailure,
        ModelStreamEvent,
    },
};

// Logical queue charge, not a limit on the provider or the process heap.
// A single larger allowed frame occupies the whole queue budget.
const STREAM_QUEUE_BUDGET: NonZeroU32 = NonZeroU32::new(16 * 1024 * 1024).unwrap();

#[derive(Default)]
pub(super) struct ModelStreams {
    fifo: Fifo<CanonicalMessage, ModelEnd>,
}

enum ModelEnd {
    Response(CanonicalModelResponse),
    Failure(ModelFailure),
}

fn frame_weight(frame: &Frame<CanonicalMessage, ModelEnd>) -> usize {
    let limit = STREAM_QUEUE_BUDGET.get() as usize;
    match frame {
        Frame::Item(message) => weight::message(message, limit),
        Frame::End(ModelEnd::Response(response)) => weight::response(response, limit),
        Frame::End(ModelEnd::Failure(failure)) => weight::failure(failure, limit),
    }
}

fn model_stream_error(error: FifoError) -> anyhow::Error {
    match error {
        FifoError::Pending => anyhow!("model stream operation already pending"),
        FifoError::Active => anyhow!("workflow already has an active model stream"),
        FifoError::Closed => anyhow!("workflow model streams are closed"),
        FifoError::Idle => anyhow!("no active model stream"),
        FifoError::UnknownCursor => anyhow!("unknown model stream cursor"),
        FifoError::MissingOutcome => anyhow!("model stream pump stopped without an outcome"),
    }
}

impl ModelStreams {
    pub(super) async fn is_active(&self) -> bool {
        self.fifo.is_active()
    }

    pub(super) async fn start(
        &self,
        ctx: &ExecutionContext,
        request: CanonicalModelRequest,
    ) -> Result<WorkflowModelStreamCursor> {
        // Completed items only. One ordered queue bounds both entries and
        // its logical payload charge, independent of provider token counts.
        let id = self
            .fifo
            .start(64, STREAM_QUEUE_BUDGET, |sender| {
                // The pump needs the bound model, not an owner of the
                // workflow's tool, hook and approval state during backpressure.
                let model = ctx.require_model().cloned();
                tokio::spawn(with_model_call_origin(
                    ModelCallOrigin::Direct,
                    async move {
                        let result = async {
                            let model = model?;
                            let mut stream = model.stream(request).await?;
                            while let Some(event) = stream.next().await {
                                let item = match event? {
                                    ModelStreamEvent::MessageCompleted { message } => {
                                        Frame::Item(message)
                                    }
                                    ModelStreamEvent::Response { response } => {
                                        Frame::End(ModelEnd::Response(response))
                                    }
                                    ModelStreamEvent::Error { failure } => {
                                        Frame::End(ModelEnd::Failure(failure))
                                    }
                                    _ => continue,
                                };
                                let terminal = item.is_end();
                                let size = frame_weight(&item);
                                if sender.send(item, size).await.is_err() || terminal {
                                    return Ok(());
                                }
                            }
                            Err(anyhow!("model stream ended without a terminal outcome"))
                        }
                        .await;
                        if let Err(error) = result {
                            let item =
                                Frame::End(ModelEnd::Failure(ModelFailure::from_error(&error)));
                            let size = frame_weight(&item);
                            let _ = sender.send(item, size).await;
                        }
                    },
                ))
            })
            .map_err(model_stream_error)?;
        Ok(WorkflowModelStreamCursor { stream_id: id })
    }

    pub(super) async fn next(
        &self,
        cursor: WorkflowModelStreamCursor,
    ) -> Result<WorkflowModelStreamItem> {
        let frame = self
            .fifo
            .next(cursor.stream_id)
            .await
            .map_err(model_stream_error)?;
        Ok(match frame {
            Frame::Item(message) => WorkflowModelStreamItem::MessageCompleted { message },
            Frame::End(ModelEnd::Response(response)) => {
                WorkflowModelStreamItem::Response { response }
            }
            Frame::End(ModelEnd::Failure(failure)) => WorkflowModelStreamItem::Error { failure },
        })
    }

    pub(super) async fn close(&self) -> bool {
        self.fifo.close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn weighted_model_pump_preserves_normal_items_and_both_terminal_outcomes() {
        use std::{borrow::Cow, sync::Arc};

        use crate::{
            contracts::{CancellationToken, ExecutionScope, Model, ModelEventStream, ToolRegistry},
            domain::ModelRef,
            model_standard::{FinishReason, MessageRole, ModelCapabilities},
        };

        struct Fixture(Vec<ModelStreamEvent>);

        #[async_trait::async_trait]
        impl Model for Fixture {
            fn id(&self) -> Cow<'static, str> {
                "fixture".into()
            }

            fn capabilities(&self, _: &ModelRef) -> Result<ModelCapabilities> {
                Ok(ModelCapabilities::empty())
            }

            async fn stream(&self, _: CanonicalModelRequest) -> Result<ModelEventStream> {
                Ok(Box::pin(futures_util::stream::iter(
                    self.0.clone().into_iter().map(Ok),
                )))
            }
        }

        for fails in [false, true] {
            let message = CanonicalMessage::text(MessageRole::Assistant, "fixture");
            let expected = CanonicalModelResponse::new(message.clone(), vec![], FinishReason::Stop);
            let failure = ModelFailure::other("fixture failed")
                .with_completed_messages(vec![message.clone()]);
            let terminal = if fails {
                ModelStreamEvent::Error {
                    failure: failure.clone(),
                }
            } else {
                ModelStreamEvent::Response {
                    response: expected.clone(),
                }
            };
            let ctx = ExecutionContext::new(
                ExecutionScope::fresh(CancellationToken::new()),
                0,
                Some(Arc::new(Fixture(vec![
                    ModelStreamEvent::MessageCompleted {
                        message: message.clone(),
                    },
                    terminal,
                ]))),
                ToolRegistry::default(),
                Arc::new(crate::stubs::DenyAllPolicy),
                Arc::new(crate::core::HeadlessApprovalTransport),
            );
            let streams = ModelStreams::default();
            let hooks = Arc::downgrade(&ctx.hooks);
            let cursor = streams
                .start(
                    &ctx,
                    CanonicalModelRequest::new(ModelRef::new("fixture", "model"), vec![]),
                )
                .await
                .unwrap();
            drop(ctx);
            assert!(
                hooks.upgrade().is_none(),
                "model pump retained unrelated workflow hooks"
            );
            assert!(matches!(
                streams.next(cursor.clone()).await.unwrap(),
                WorkflowModelStreamItem::MessageCompleted { message: item } if item == message
            ));
            assert!(streams.is_active().await);
            match streams.next(cursor).await.unwrap() {
                WorkflowModelStreamItem::Response { response } if !fails => {
                    assert_eq!(response, expected)
                }
                WorkflowModelStreamItem::Error { failure: outcome } if fails => {
                    assert_eq!(outcome, failure)
                }
                _ => panic!("unexpected fixture outcome"),
            }
            assert!(!streams.is_active().await);
        }
    }

    #[tokio::test]
    async fn cursor_validation_and_cleanup_do_not_leave_a_pending_next() {
        let streams = ModelStreams::default();
        let (test_sender, test_receiver) = tokio::sync::oneshot::channel();
        let cursor = WorkflowModelStreamCursor {
            stream_id: streams
                .fifo
                .start(1, STREAM_QUEUE_BUDGET, |sender| {
                    assert!(test_sender.send(sender).is_ok());
                    tokio::spawn(std::future::pending())
                })
                .unwrap(),
        };
        let sender = test_receiver.await.unwrap();
        let foreign = WorkflowModelStreamCursor {
            stream_id: uuid::Uuid::new_v4(),
        };
        assert!(
            streams
                .next(foreign)
                .await
                .unwrap_err()
                .to_string()
                .contains("unknown model stream cursor")
        );
        let mut pending = Box::pin(streams.next(cursor.clone()));
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), streams.is_active())
                .await
                .unwrap()
        );
        assert!(
            streams
                .next(cursor.clone())
                .await
                .unwrap_err()
                .to_string()
                .contains("operation already pending")
        );
        // Close must wake a next holding the slot mutex, even without root cancel.
        let (pending, closed) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(pending, streams.close())
        })
        .await
        .unwrap();
        assert!(pending.is_err());
        assert!(closed);
        assert!(sender.is_closed());
        assert!(streams.next(cursor).await.is_err());
        assert!(!streams.close().await);
        assert!(!streams.is_active().await);
    }
}
