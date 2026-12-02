use crate::contracts::CancellationToken;
use std::{future::Future, time::Duration};

/// Keep polling an in-flight invocation briefly so its adapter can deliver cancellation.
pub(super) async fn cancel_and_settle(token: &CancellationToken, invocation: impl Future) {
    token.cancel();
    let _ = tokio::time::timeout(Duration::from_millis(500), invocation).await;
}
