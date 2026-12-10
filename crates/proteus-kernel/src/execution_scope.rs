use proteus_kernel_contracts::ids::{ExecutionId, new_execution_id};

use crate::CancellationToken;

/// Generic identity and cancellation boundary for one logical workload.
///
/// The scope deliberately owns no runtime services, chat identity, history or
/// process-broker lineage.
#[derive(Debug, Clone)]
pub struct ExecutionScope {
    pub execution_id: ExecutionId,
    pub cancellation: CancellationToken,
}

/// Local kernel transition failure; domain errors retain their exact meaning.
#[derive(Debug, PartialEq, Eq)]
pub enum AcceptanceError<E> {
    Cancelled,
    Domain(E),
}

impl ExecutionScope {
    pub fn new(execution_id: ExecutionId, cancellation: CancellationToken) -> Self {
        Self {
            execution_id,
            cancellation,
        }
    }

    pub fn fresh(cancellation: CancellationToken) -> Self {
        Self::new(new_execution_id(), cancellation)
    }

    /// Creates a targeted cancellation view of the same logical execution.
    /// This is not a child execution and therefore preserves `ExecutionId`.
    pub fn child_cancellation_scope(&self) -> Self {
        Self::new(self.execution_id, self.cancellation.child_token())
    }
}

/// One execution with its original domain-selected binding, not a live registry.
/// Reload, policy and concrete binding types remain the caller's responsibility.
pub struct AdmittedExecution<Binding> {
    scope: ExecutionScope,
    binding: Binding,
}

impl<Binding> AdmittedExecution<Binding> {
    pub fn new(scope: ExecutionScope, binding: Binding) -> Self {
        Self { scope, binding }
    }

    pub fn scope(&self) -> &ExecutionScope {
        &self.scope
    }

    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    /// Move a computed candidate to its domain port with the admitted binding.
    ///
    /// Consuming the admission makes the handoff single-use. Cancellation
    /// observed before the handoff prevents entry into the port. After the
    /// check, the single attempt is awaited even if cancellation arrives.
    /// Only the domain can resolve an uncertain commit; this does not retry
    /// or interpret the receipt.
    pub async fn accept_candidate<Candidate, Receipt, Error>(
        self,
        candidate: Candidate,
        accept: impl AsyncFnOnce(&Binding, Candidate) -> Result<Receipt, Error>,
    ) -> Result<Receipt, AcceptanceError<Error>> {
        if self.scope.cancellation.is_cancelled() {
            return Err(AcceptanceError::Cancelled);
        }
        accept(&self.binding, candidate)
            .await
            .map_err(AcceptanceError::Domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn canceled_candidate_never_enters_domain_acceptance() {
        let scope = ExecutionScope::fresh(CancellationToken::new());
        scope.cancellation.cancel();

        let result = AdmittedExecution::new(scope, ())
            .accept_candidate(42, async |_, _| -> Result<(), ()> {
                panic!("a canceled candidate must not enter the acceptance port")
            })
            .await;

        assert_eq!(result, Err(AcceptanceError::Cancelled));
    }

    #[tokio::test]
    async fn cancellation_during_acceptance_preserves_the_receipt() {
        let scope = ExecutionScope::fresh(CancellationToken::new());

        let result = AdmittedExecution::new(scope.clone(), ())
            .accept_candidate(String::from("result"), async |_, candidate| {
                scope.cancellation.cancel();
                tokio::task::yield_now().await;
                Ok::<_, ()>(candidate)
            })
            .await;

        assert_eq!(result, Ok(String::from("result")));
    }

    #[tokio::test]
    async fn uncertain_domain_outcome_is_neither_cancellation_nor_retry() {
        let scope = ExecutionScope::fresh(CancellationToken::new());
        let mut attempts = 0;

        let result = AdmittedExecution::new(scope.clone(), ())
            .accept_candidate(42, async |_, _| {
                attempts += 1;
                scope.cancellation.cancel();
                tokio::task::yield_now().await;
                Err::<(), _>("receipt unconfirmed")
            })
            .await;

        assert_eq!(attempts, 1);
        assert_eq!(result, Err(AcceptanceError::Domain("receipt unconfirmed")));
    }

    #[tokio::test]
    async fn acceptance_receives_the_original_binding_after_selection_changes() {
        use std::sync::Arc;

        let mut current = Arc::new(String::from("old"));
        let first = AdmittedExecution::new(
            ExecutionScope::fresh(CancellationToken::new()),
            Arc::clone(&current),
        );
        let dispatched_binding = Arc::clone(first.binding());
        current = Arc::new(String::from("new"));
        let second = AdmittedExecution::new(
            ExecutionScope::fresh(CancellationToken::new()),
            Arc::clone(&current),
        );
        let accepted = first
            .accept_candidate((), async |binding, ()| {
                assert!(Arc::ptr_eq(binding, &dispatched_binding));
                Ok::<_, ()>(Arc::clone(binding))
            })
            .await
            .unwrap();

        assert!(Arc::ptr_eq(&accepted, &dispatched_binding));
        assert!(!Arc::ptr_eq(&accepted, second.binding()));
        assert_eq!(second.binding().as_str(), "new");
    }

    #[test]
    fn child_cancellation_retains_execution_identity_and_stays_local() {
        let scope = ExecutionScope::fresh(CancellationToken::new());
        let child = scope.child_cancellation_scope();
        let sibling = scope.child_cancellation_scope();

        assert_eq!(scope.execution_id, child.execution_id);
        assert_eq!(scope.execution_id, sibling.execution_id);
        child.cancellation.cancel();
        assert!(!scope.cancellation.is_cancelled());
        assert!(!sibling.cancellation.is_cancelled());
        scope.cancellation.cancel();
        assert!(sibling.cancellation.is_cancelled());
    }
}
