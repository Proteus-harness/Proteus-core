use std::future::Future;

use crate::contracts::{CancellationToken, ModelCallOrigin, OperationOwner};

tokio::task_local! {
    static MODEL_CALL_ORIGIN: ModelCallOrigin;
}

pub(crate) fn current_model_call_origin() -> ModelCallOrigin {
    // Generic detached Model users have no host callback to scope explicitly.
    MODEL_CALL_ORIGIN
        .try_with(|origin| *origin)
        .unwrap_or(ModelCallOrigin::Direct)
}

pub(crate) async fn with_model_call_origin<F>(origin: ModelCallOrigin, future: F) -> F::Output
where
    F: Future,
{
    MODEL_CALL_ORIGIN.scope(origin, future).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nested_and_concurrent_scopes_restore_and_isolate_origin() {
        assert_eq!(current_model_call_origin(), ModelCallOrigin::Direct);

        let direct = with_model_call_origin(ModelCallOrigin::Direct, async {
            tokio::task::yield_now().await;
            current_model_call_origin()
        });
        let compactor = with_model_call_origin(ModelCallOrigin::Auxiliary, async {
            assert_eq!(current_model_call_origin(), ModelCallOrigin::Auxiliary);
            let nested = with_model_call_origin(ModelCallOrigin::Direct, async {
                tokio::task::yield_now().await;
                current_model_call_origin()
            })
            .await;
            (nested, current_model_call_origin())
        });

        let (direct, (nested, restored)) = tokio::join!(direct, compactor);
        assert_eq!(direct, ModelCallOrigin::Direct);
        assert_eq!(nested, ModelCallOrigin::Direct);
        assert_eq!(restored, ModelCallOrigin::Auxiliary);
        assert_eq!(current_model_call_origin(), ModelCallOrigin::Direct);
    }

    #[tokio::test]
    async fn operation_frame_is_restored_as_a_unit() {
        fn observed(fallback: &CancellationToken) -> (OperationOwner, Vec<usize>, bool) {
            (
                current_operation_owner(),
                current_tool_lineage(),
                operation_cancellation(fallback).is_cancelled(),
            )
        }

        let fallback = CancellationToken::new();
        fallback.cancel();
        let outer_owner = OperationOwner::Hook {
            invocation_id: uuid::Uuid::from_u128(1),
        };
        let inner_owner = OperationOwner::Hook {
            invocation_id: uuid::Uuid::from_u128(2),
        };
        let sibling_owner = OperationOwner::Hook {
            invocation_id: uuid::Uuid::from_u128(3),
        };
        let outer_token = CancellationToken::new();
        let inner_token = outer_token.child_token();
        let sibling_token = CancellationToken::new();
        let expected_outer = (outer_owner.clone(), vec![4], false);
        let expected_inner = (inner_owner.clone(), vec![4, 9], true);
        let expected_sibling = (sibling_owner.clone(), vec![8], false);

        let primary = OperationFrame::new(outer_owner, vec![4], outer_token.clone()).scope(async {
            assert_eq!(observed(&fallback), expected_outer);
            OperationFrame::new(inner_owner, vec![4, 9], inner_token.clone())
                .scope(async {
                    tokio::task::yield_now().await;
                    assert_eq!(
                        observed(&fallback),
                        (expected_inner.0.clone(), vec![4, 9], false)
                    );
                    inner_token.cancel();
                    assert_eq!(observed(&fallback), expected_inner);
                    assert_eq!(current_model_call_origin(), ModelCallOrigin::Direct);
                })
                .await;
            assert_eq!(observed(&fallback), expected_outer);
        });

        let sibling =
            OperationFrame::new(sibling_owner, vec![8], sibling_token.clone()).scope(async {
                tokio::task::yield_now().await;
                assert_eq!(observed(&fallback), expected_sibling);
            });
        tokio::join!(primary, sibling);
        assert!(!outer_token.is_cancelled());
        assert!(!sibling_token.is_cancelled());
        assert_eq!(
            observed(&fallback),
            (OperationOwner::Workflow, vec![], true)
        );
    }
}

// These values belong to one host invocation and are always installed together.
#[derive(Clone)]
pub(super) struct OperationFrame {
    owner: OperationOwner,
    lineage: Vec<usize>,
    pub(super) cancellation: CancellationToken,
}

impl OperationFrame {
    pub(super) fn new(
        owner: OperationOwner,
        lineage: Vec<usize>,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            owner,
            lineage,
            cancellation,
        }
    }

    pub(super) async fn scope<F: Future>(self, future: F) -> F::Output {
        OPERATION_FRAME.scope(self, future).await
    }
}

tokio::task_local! {
    static OPERATION_FRAME: OperationFrame;
}

pub(crate) fn current_operation_owner() -> OperationOwner {
    OPERATION_FRAME
        .try_with(|frame| frame.owner.clone())
        .unwrap_or(OperationOwner::Workflow)
}
pub(crate) fn current_tool_lineage() -> Vec<usize> {
    OPERATION_FRAME
        .try_with(|frame| frame.lineage.clone())
        .unwrap_or_default()
}
pub(crate) fn operation_cancellation(fallback: &CancellationToken) -> CancellationToken {
    OPERATION_FRAME
        .try_with(|frame| frame.cancellation.clone())
        .unwrap_or_else(|_| fallback.clone())
}
