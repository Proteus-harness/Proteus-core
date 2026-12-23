use super::*;
use crate::{
    contracts::{
        ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution, HISTORY_REF_KEY,
        HistoryIndexPage, HistorySelection, HistorySelectionQuery, HookHost,
        WorkflowHistoryInterruption,
    },
    domain::{ToolResult, new_session_id, new_thread_id, new_turn_id},
    model_standard::{CanonicalMessage, ContentPart, HistoryPages, MessageRole},
};

struct Projection {
    pages: Mutex<Vec<(usize, usize)>>,
    visits: Mutex<Vec<bool>>,
    compact: bool,
}

#[async_trait]
impl HookHandler for Projection {
    fn indexes_history(&self) -> bool {
        true
    }
    fn needs_conversation(&self) -> bool {
        false
    }
    fn projects_model_context(&self) -> bool {
        true
    }
    async fn select_history(
        &self,
        query: HistorySelectionQuery,
        _: &CancellationToken,
    ) -> Result<Option<HistorySelection>> {
        let hidden = if self.pages.lock().unwrap().is_empty() {
            vec![]
        } else {
            vec![1..3]
        };
        Ok(Some(HistorySelection {
            revision: query.revision,
            hidden,
        }))
    }
    async fn prime_history(&self, page: HistoryIndexPage, _: &CancellationToken) -> Result<bool> {
        self.pages
            .lock()
            .unwrap()
            .push((page.start, page.messages.len()));
        Ok(true)
    }
    async fn invoke(&self, input: HookInput, _: Arc<dyn HookHost>) -> Result<HookResponse> {
        let rows = match &input.event {
            HookEvent::BeforeContext { input, .. } => &input.messages,
            HookEvent::BeforeModel { request, .. } => &request.messages,
            _ => panic!(),
        };
        let projected = rows[1].metadata.get(HISTORY_REF_KEY).is_some();
        self.visits.lock().unwrap().push(projected);
        if projected {
            return Ok(HookResponse::RequireHistory);
        }
        assert!(rows[2].parts.with_parts(|p| matches!(&p[0].payload,
            ContentPart::ToolResult { result } if result.output.len() == 5 * 1024 * 1024)));
        Ok(match input.event {
            HookEvent::BeforeModel { request, .. } => HookResponse::ModelContext {
                messages: request.messages,
                instructions: request.instructions,
            },
            HookEvent::BeforeContext { output, .. } if self.compact => {
                HookResponse::ContextPreparation {
                    output: ContextPreparationOutput::changed(
                        vec![output.messages.last().unwrap().clone()],
                        Some("summary".into()),
                    ),
                }
            }
            _ => HookResponse::Continue,
        })
    }
}

fn setup(
    compact: bool,
) -> (
    RuntimeHookChain,
    Arc<Projection>,
    ExecutionAttribution,
    Vec<CanonicalMessage>,
) {
    let (mut chain, _) = chain(&[], CancellationToken::new());
    chain.full_trace = false;
    let hook = Arc::new(Projection {
        pages: Default::default(),
        visits: Default::default(),
        compact,
    });
    chain.handlers.push(("indexed".into(), hook.clone()));
    let owner = ExecutionAttribution::for_turn(
        chain.scope.execution_id,
        new_session_id(),
        new_thread_id(),
        new_turn_id(),
    );
    let call = ToolCall::new(new_call_id(), "read", serde_json::json!({}));
    let result = ToolResult::ok(call.id.clone(), "x".repeat(5 * 1024 * 1024));
    let mut rows = vec![
        CanonicalMessage::text(MessageRole::User, "original"),
        CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }]),
        CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]),
        CanonicalMessage::text(MessageRole::User, "current"),
    ];
    HistoryPages::default().evict(&mut rows).unwrap();
    (chain, hook, owner, rows)
}

#[tokio::test]
async fn cold_projection_preserves_acks_and_reactivates_only_the_requested_hook() {
    let (chain, hook, owner, original) = setup(false);
    let mut rows = original.clone();
    assert!(
        chain
            .project_history(owner, std::path::Path::new("."), 7, &mut rows, &[])
            .await
            .unwrap()
    );
    assert_eq!(*hook.pages.lock().unwrap(), [(0, 2), (2, 1), (3, 1)]);
    assert!(rows[2].parts.is_empty() && original[2].parts.is_cold());
    let mut ack = original.clone();
    ack.push(CanonicalMessage::text(MessageRole::Assistant, "after"));
    chain.project_history_ack(&mut ack).unwrap();
    assert_eq!(&ack[..4], rows);
    assert_eq!(ack[4].display_text(), "after");
    let mut event = model_event();
    if let HookEvent::BeforeModel { request, .. } = &mut event {
        request.messages = rows;
    }
    let mut invocation = bound_input(&chain, event);
    invocation.attribution = owner;
    let HookEvent::BeforeModel { request, .. } = chain.apply(invocation).await.unwrap() else {
        panic!()
    };
    assert_eq!(request.messages, original);
    assert_eq!(*hook.visits.lock().unwrap(), [true, false]);
    assert!(original[2].parts.is_cold());
}

#[tokio::test]
async fn retry_preserves_private_input_and_records_only_canonical_compaction() {
    for compact in [true, false] {
        let (mut chain, hook, owner, original) = setup(compact);
        let recorded = Arc::new(RecordedHooks::default());
        chain.recorder = recorded.clone();
        let mut rows = original.clone();
        assert!(
            chain
                .project_history(owner, std::path::Path::new("."), 8, &mut rows, &[])
                .await
                .unwrap()
        );
        let mut invocation = bound_input(
            &chain,
            HookEvent::BeforeContext {
                input: ContextPreparationInput::new(rows.clone(), None),
                output: ContextPreparationOutput::unchanged(rows.clone()),
                target: None,
                model_capabilities: None,
            },
        );
        invocation.attribution = owner;
        let HookEvent::BeforeContext { input, output, .. } = chain.apply(invocation).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(input.messages, rows);
        assert_eq!(output.changed, compact);
        assert_eq!(
            output.messages,
            if compact {
                original[3..].to_vec()
            } else {
                rows
            }
        );
        assert_eq!(*hook.visits.lock().unwrap(), [true, false]);
        let traces = recorded.0.lock().unwrap();
        assert_eq!(traces.len(), usize::from(compact));
        if compact {
            let HookEvent::BeforeContext { input, .. } = &traces[0].input.event else {
                panic!()
            };
            assert_eq!(input.messages, original);
            assert_eq!(traces[0].steps.len(), 1);
        }
    }
}

#[test]
fn reject_stale_overlapping_partial_or_forged_refs_without_loading_pages() {
    let (_, _, owner, rows) = setup(false);
    let bind = |revision, hidden| {
        history::IndexedHistory::bind(owner, 42, &rows, HistorySelection { revision, hidden }, &[])
    };
    assert!(bind(41, vec![1..3]).is_err());
    for plan in [
        vec![1..2],
        vec![2..3],
        vec![0..3],
        vec![1..4],
        vec![1..3, 2..3],
    ] {
        assert!(bind(42, plan).is_err());
    }
    let anchor = WorkflowHistoryInterruption {
        turn_id: new_turn_id(),
        after_message_id: rows[2].id,
    };
    assert!(
        history::IndexedHistory::bind(
            owner,
            42,
            &rows,
            HistorySelection {
                revision: 42,
                hidden: vec![1..3]
            },
            &[anchor]
        )
        .is_err()
    );
    let bound = bind(42, vec![1..3]).unwrap();
    let mut projected = rows.clone();
    bound.project(&mut projected).unwrap();
    let mut forged = projected.clone();
    forged[2].metadata[HISTORY_REF_KEY] = "other".into();
    assert!(bound.restore(&mut forged).is_err());
    assert_eq!(forged[1], projected[1]);
    for change in 0..4 {
        let mut forged = projected.clone();
        match change {
            0 => forged[2].name = Some("different".into()),
            1 => forged[2].tool_call_id = Some("mismatch".into()),
            2 => forged[2].role = MessageRole::Assistant,
            _ => forged[2].parts = rows[0].parts.clone(),
        }
        assert!(bound.restore(&mut forged).is_err());
        assert_eq!(forged[1], projected[1]);
    }
    let mut restored = projected.clone();
    bound.restore(&mut restored).unwrap();
    assert_eq!(restored, rows);
    projected.swap(1, 2);
    assert!(bound.restore(&mut projected).is_err());
    assert!(rows[2].parts.is_cold());
}
