//! A background child can bind after the parent turn has settled. Refresh its
//! saved tool link once per burst, without polling or retaining another runtime.
use super::AppEventPublisher;
use crate::app_server::AppServerEvent;

#[derive(Default)]
pub(super) struct State {
    running: bool,
    pending: bool,
}

#[cfg(all(test, unix))]
#[path = "binding_refresh_tests.rs"]
mod storage_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::app_protocol::{AppExecutionState, AppRun, AppRunStatus};

    #[tokio::test]
    async fn binding_after_settlement_read_is_retained_until_idle_publication() {
        let (events, _) = super::super::test_event_channel(8);
        let _ = events.send(AppServerEvent::ExecutionUpdated {
            execution: AppExecutionState {
                active: Some(AppRun {
                    run_id: "settling-parent".into(),
                    options: Default::default(),
                    status: AppRunStatus::Running,
                    error: None,
                }),
                last: None,
            },
        });
        // The parent has read its journal prefix, but has not published idle.
        // A child binding arriving now must survive the stale prefix's install.
        for _ in 0..10 {
            events.refresh_idle_child_binding();
        }
        {
            let state = events.lock_binding_refresh();
            assert!(state.pending);
            assert!(
                !state.running,
                "an active parent must not start a projection"
            );
        }
        events.finish_progress(Ok(Vec::new().into()));
        assert!(events.lock_binding_refresh().pending);
        let _ = events.send(AppServerEvent::ExecutionUpdated {
            execution: Default::default(),
        });
        assert!(events.lock_binding_refresh().running);
        // This publisher has no runtime/store. The scheduled drain still must
        // finish and consume the request; no extra runtime is manufactured.
        tokio::time::timeout(std::time::Duration::from_millis(200), async {
            loop {
                if !events.lock_binding_refresh().running {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!events.lock_binding_refresh().pending);
    }
}

impl AppEventPublisher {
    pub(super) fn refresh_idle_child_binding(&self) {
        self.lock_binding_refresh().pending = true;
        self.drain_child_bindings();
    }

    pub(in crate::app_server) fn drain_child_bindings(&self) {
        {
            let view = self.lock_view();
            // The settlement projection can precede a late append. Retain the
            // request even while active and drain it on the idle publication.
            if view.run_is_active() {
                return;
            }
        }
        let mut refresh = self.lock_binding_refresh();
        if !refresh.pending || refresh.running {
            return;
        }
        refresh.running = true;
        drop(refresh);
        let events = self.clone();
        tokio::spawn(async move {
            loop {
                let source = {
                    let view = events.lock_view();
                    let mut refresh = events.lock_binding_refresh();
                    if view.run_is_active() || !refresh.pending {
                        refresh.running = false;
                        return;
                    }
                    refresh.pending = false;
                    let store = view.session_store();
                    view.history_identity().zip(store)
                };
                if let Some((baseline, store)) = source {
                    #[cfg(unix)]
                    let repair = store.lock_display_repair().await;
                    let expected = baseline.clone();
                    let view = events.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        #[cfg(unix)]
                        let _repair = repair;
                        if !view.is_idle_window(&expected) {
                            return Ok(None);
                        }
                        // Settlement or another reader may already have
                        // projected this exact binding. A stale/corrupt cache
                        // still needs the ordinary full source validation.
                        #[cfg(unix)]
                        if let Some((_, view)) = store.cached_startup_view() {
                            return Ok(Some(
                                crate::app_server::read_model::CompletedTranscript::from_projection(
                                    view, false,
                                ),
                            ));
                        }
                        crate::app_server::read_model::project_completed_transcript(&store)
                            .map(Some)
                    })
                    .await;
                    let result = match result {
                        Ok(result) => result,
                        Err(error) => Err(anyhow::anyhow!(
                            "child binding projection task failed: {error}"
                        )),
                    };
                    match result {
                        Ok(Some(history)) => {
                            // A newer settlement/clear wins over this refresh.
                            match events.refresh_idle_history(&baseline, history) {
                                Ok(true) => {}
                                Ok(false) => {
                                    // A new admission may have overtaken this
                                    // blocking read. Its idle edge must retry.
                                    events.lock_binding_refresh().pending = true;
                                }
                                Err(error) => {
                                    let _ = events.send(AppServerEvent::Error {
                                        message: format!(
                                            "Не удалось обновить ссылку на чат субагента: {error:#}"
                                        ),
                                    });
                                }
                            }
                        }
                        Ok(None) => {
                            events.lock_binding_refresh().pending = true;
                        }
                        Err(error) => {
                            let message =
                                format!("Не удалось обновить ссылку на чат субагента: {error:#}");
                            eprintln!("warning: {message}");
                            let _ = events.send(AppServerEvent::Error { message });
                        }
                    }
                }
                let mut refresh = events.lock_binding_refresh();
                if !refresh.pending {
                    refresh.running = false;
                    return;
                }
            }
        });
    }
}
