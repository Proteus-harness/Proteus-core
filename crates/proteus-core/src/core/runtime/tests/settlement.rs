use super::*;
use crate::{
    contracts::{
        HookEvent, HookHandler, HookHost, HookInput, HookResponse, HookStepOutcome, HookTurnStatus,
    },
    core::{JournalEntry, SessionStore, TurnSettlementStatus},
};
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct HangingSettlementHook {
    invocations: AtomicUsize,
    dropped: AtomicBool,
}

#[async_trait]
impl HookHandler for HangingSettlementHook {
    async fn invoke(&self, input: HookInput, _: Arc<dyn HookHost>) -> Result<HookResponse> {
        if matches!(
            input.event,
            HookEvent::TurnSettled {
                status: HookTurnStatus::Timeout,
                ..
            }
        ) {
            struct MarkDropped<'a>(&'a AtomicBool);
            impl Drop for MarkDropped<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }

            let _mark_dropped = MarkDropped(&self.dropped);
            self.invocations.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        } else {
            Ok(HookResponse::Continue)
        }
    }
}

#[tokio::test]
async fn hanging_settlement_hook_preserves_durable_timeout_and_releases_the_turn() {
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    let storage = crate::test_support::storage(std::path::Path::new("."));
    let mut config = AppConfig::default();
    config.runtime.workflow_timeout_ms = 50;
    let runtime = AgentRuntime::builder(config, root.path().to_owned())
        .with_session_storage(storage.clone())
        .with_config_path(Some(&config_path))
        .with_module_catalog(test_catalog())
        .build()
        .unwrap();
    let hook = Arc::new(HangingSettlementHook::default());
    {
        let mut state = runtime.services.execution_state.write().await;
        let registry = state.registry_mut();
        registry.workflow = Arc::new(HangingWorkflow);
        registry.hooks = vec![
            ("hanging-settlement".into(), hook.clone()),
            ("second-settlement".into(), hook.clone()),
        ];
    }

    let error = tokio::time::timeout(Duration::from_secs(10), runtime.run("initial".into()))
        .await
        .expect("turn finalization must finish despite the hanging hook")
        .expect_err("workflow must time out");
    assert_eq!(
        error.downcast_ref::<TurnAbort>(),
        Some(&TurnAbort::WorkflowTimeout { timeout_ms: 50 })
    );
    assert_eq!(hook.invocations.load(Ordering::SeqCst), 1);
    assert!(hook.dropped.load(Ordering::SeqCst));

    replace_workflow_for_test(
        &runtime,
        Arc::new(ExecutionScopeProbeWorkflow {
            seen: Default::default(),
        }),
    )
    .await;
    let output = tokio::time::timeout(Duration::from_secs(10), runtime.run("next".into()))
        .await
        .expect("finalization must release the next turn")
        .expect("next turn succeeds");
    assert_eq!(output.text, "done");

    let session_dir = runtime.session_dir().expect("persisted session").to_owned();
    drop(runtime);
    let cold = SessionStore::open(storage, session_dir)
        .unwrap()
        .load_projection()
        .expect("cold journal projection");
    assert!(cold.unsettled_turns.is_empty());
    let settlements = cold
        .records
        .iter()
        .filter_map(|record| match &record.entry {
            JournalEntry::TurnSettled(turn) => Some((record, turn)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [(timeout_record, timed_out), (_, succeeded)] = settlements.as_slice() else {
        panic!("expected one durable settlement per turn");
    };
    assert_eq!(timed_out.status, TurnSettlementStatus::Timeout);
    assert_eq!(timed_out.error, Some(format!("{error:#}")));
    assert_eq!(succeeded.status, TurnSettlementStatus::Success);

    let timeout_trace = cold
        .records
        .iter()
        .find_map(|record| match &record.entry {
            JournalEntry::HookInvoked(trace)
                if matches!(
                    trace.input.event,
                    HookEvent::TurnSettled {
                        status: HookTurnStatus::Timeout,
                        ..
                    }
                ) =>
            {
                Some((record, trace))
            }
            _ => None,
        })
        .expect("cleanup failure is recorded");
    let (hook_record, timeout_trace) = timeout_trace;
    assert_eq!(hook_record.turn_id, timeout_record.turn_id);
    let opening = cold
        .records
        .iter()
        .find(|record| {
            record.turn_id == timeout_record.turn_id
                && matches!(&record.entry, JournalEntry::TurnOpened(_))
        })
        .expect("timed-out turn was opened");
    assert!(opening.execution_id.is_some());
    assert_eq!(hook_record.execution_id, opening.execution_id);
    assert!(opening.session_seq < hook_record.session_seq);
    assert!(hook_record.session_seq < timeout_record.session_seq);
    let [step] = timeout_trace.steps.as_slice() else {
        panic!("only the first hook should have been invoked");
    };
    assert_eq!(step.module_id, "hanging-settlement");
    assert!(matches!(
        &step.outcome,
        HookStepOutcome::Failed { message, .. } if message.contains("turn_settled hook chain timed out")
    ));
}
