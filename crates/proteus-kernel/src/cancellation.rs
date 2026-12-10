use std::{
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
    children: Mutex<Vec<Weak<CancellationState>>>,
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
        let child = Arc::new(CancellationState::default());
        {
            let mut children = self
                .inner
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            children.retain(|entry| entry.strong_count() > 0);
            children.push(Arc::downgrade(&child));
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

fn cancel_state(state: &Arc<CancellationState>) {
    if state.cancelled.swap(true, Ordering::SeqCst) {
        return;
    }
    state.notify.notify_waiters();
    let children = {
        let mut children = state
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *children)
    };
    for child in children {
        if let Some(child) = child.upgrade() {
            cancel_state(&child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn child_token_of_cancelled_parent_is_already_cancelled() {
        let parent = CancellationToken::new();
        parent.cancel();

        let child = parent.child_token();

        assert!(child.is_cancelled());
    }
}
