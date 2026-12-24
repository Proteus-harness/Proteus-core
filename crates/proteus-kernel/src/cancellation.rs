use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::Notify;

#[derive(Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationState>,
}

#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    notify: Notify,
    /// Дочерние токены (`child_token`): cancel родителя каскадится вниз,
    /// cancel ребёнка родителя не трогает. Weak — жизнью ребёнка владеет
    /// его собственный держатель, родитель только доставляет cancel.
    children: Mutex<HashMap<usize, Weak<CancellationState>>>,
    parent: Weak<CancellationState>,
}

impl Drop for CancellationState {
    fn drop(&mut self) {
        if let Some(parent) = self.parent.upgrade() {
            let key = self as *const Self as usize;
            let mut children = parent
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if children.remove(&key).is_some() && children.is_empty() && children.capacity() > 32 {
                // Keep small registries reusable, but release large idle
                // storage without allocating another table during Drop.
                *children = HashMap::new();
            }
        }
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        cancel_state(&self.inner);
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        wait_for_cancellation(&self.inner, || {}).await;
    }

    /// Дочерний токен: отменяется вместе с родителем, но его собственный
    /// `cancel()` не влияет на родителя. Основа per-child cancellation
    /// (например, отмена одного субагента без отмены родительского turn-а).
    pub fn child_token(&self) -> Self {
        let mut child = CancellationState::default();
        child.parent = Arc::downgrade(&self.inner);
        let child = Arc::new(child);
        {
            let mut children = self
                .inner
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.is_cancelled() {
                // The Arc's data address is stable until this child drops.
                children.insert(Arc::as_ptr(&child) as usize, Arc::downgrade(&child));
            }
        }
        // Закрывает гонку: cancel родителя мог пройти до регистрации ребёнка
        // и не увидеть его в списке.
        if self.is_cancelled() {
            cancel_state(&child);
        }
        Self { inner: child }
    }
}

async fn wait_for_cancellation(state: &Arc<CancellationState>, waiter_registered: impl FnOnce()) {
    // `notify_waiters` does not leave a permit for a future waiter. Register
    // first, then inspect the durable flag, so cancellation in either order is
    // observed. The callback lets the unit test force that exact interleaving.
    let notified = state.notify.notified();
    waiter_registered();
    if state.cancelled.load(Ordering::SeqCst) {
        return;
    }
    notified.await;
}

fn start_cancel(state: &CancellationState) -> HashMap<usize, Weak<CancellationState>> {
    if state.cancelled.swap(true, Ordering::SeqCst) {
        return HashMap::new();
    }
    state.notify.notify_waiters();
    let mut children = state
        .children
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::take(&mut *children)
}

fn cancel_state(state: &Arc<CancellationState>) {
    let mut branches = Vec::new();
    let mut current = start_cancel(state).into_values();
    loop {
        if let Some(child) = current.next() {
            // Upgrade outside the mutex: dropping the last child owner unlinks it.
            if let Some(child) = child.upgrade() {
                let descendants = start_cancel(&child);
                if !descendants.is_empty() {
                    // Only postpone remaining siblings. A long linear chain
                    // needs neither recursive stack frames nor a heap stack.
                    if current.len() != 0 {
                        branches.push(current);
                    }
                    current = descendants.into_values();
                }
            }
        } else if let Some(siblings) = branches.pop() {
            current = siblings;
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deeply_nested_scopes_cancel_on_an_ordinary_worker_stack() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut scopes = vec![CancellationToken::new()];
                let mut siblings = Vec::new();
                for depth in 0..4_096 {
                    let parent = scopes.last().unwrap();
                    if depth % 127 == 0 {
                        siblings.push(parent.child_token());
                    }
                    scopes.push(parent.child_token());
                }
                scopes[0].cancel();
                assert!(
                    scopes
                        .iter()
                        .chain(&siblings)
                        .all(CancellationToken::is_cancelled)
                );
                assert!(
                    scopes
                        .iter()
                        .all(|scope| scope.inner.children.lock().unwrap().is_empty())
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[tokio::test]
    async fn cancellation_token_wakes_waiters() {
        let token = CancellationToken::new();
        let waiter = token.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            waiter.cancelled().await;
            tx.send(()).expect("send wake");
        });

        token.cancel();
        rx.await.expect("waiter should wake");
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_token_returns_immediately_after_cancel() {
        let token = CancellationToken::new();
        token.cancel();

        token.cancelled().await;

        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_between_waiter_registration_and_flag_check_is_observed() {
        let token = CancellationToken::new();
        let cancel = token.clone();

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_cancellation(&token.inner, move || cancel.cancel()),
        )
        .await
        .expect("cancellation after waiter registration must not be lost");

        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_wakes_all_registered_waiters() {
        let token = CancellationToken::new();
        let mut waiters = Vec::new();
        for _ in 0..8 {
            let waiter = token.clone();
            waiters.push(tokio::spawn(async move { waiter.cancelled().await }));
        }

        token.cancel();
        for waiter in waiters {
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("every registered waiter must wake")
                .expect("waiter task must complete");
        }
    }

    #[tokio::test]
    async fn parent_cancel_propagates_to_child_tokens() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        let grandchild = child.child_token();

        let waiter = grandchild.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            waiter.cancelled().await;
            tx.send(()).expect("send wake");
        });

        parent.cancel();
        rx.await.expect("grandchild waiter should wake");
        assert!(child.is_cancelled());
        assert!(grandchild.is_cancelled());
    }

    #[test]
    fn child_cancel_does_not_affect_parent() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        let sibling = parent.child_token();

        child.cancel();

        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(!sibling.is_cancelled());
    }

    #[test]
    fn parent_keeps_only_children_with_a_live_owner() {
        let parent = CancellationToken::new();
        let first = parent.child_token();
        let last_owner = first.clone();
        let sibling = parent.child_token();

        drop(first);
        assert_eq!(parent.inner.children.lock().unwrap().len(), 2);
        drop(last_owner);
        // The parent is still active and no more children have been created.
        assert_eq!(parent.inner.children.lock().unwrap().len(), 1);
        parent.cancel();
        assert!(sibling.is_cancelled());
        assert!(parent.inner.children.lock().unwrap().is_empty());
    }

    #[test]
    fn cancellation_overlapping_child_lifecycle_keeps_the_registry_clean() {
        let parent = CancellationToken::new();
        let retired = parent.child_token();
        let retained = parent.child_token();
        let start = Arc::new(std::sync::Barrier::new(2));

        let new = std::thread::scope(|scope| {
            let other = parent.clone();
            let child_start = Arc::clone(&start);
            let worker = scope.spawn(move || {
                child_start.wait();
                let new = other.child_token();
                drop(retired);
                new
            });
            start.wait();
            parent.cancel();
            worker.join().unwrap()
        });
        assert!(new.is_cancelled());
        assert!(retained.is_cancelled());
        assert!(parent.inner.children.lock().unwrap().is_empty());
    }

    #[test]
    fn child_token_of_cancelled_parent_is_already_cancelled() {
        let parent = CancellationToken::new();
        parent.cancel();

        let child = parent.child_token();

        assert!(child.is_cancelled());
        assert!(parent.inner.children.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod registry_retention_tests;
