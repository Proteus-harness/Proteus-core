use anyhow::{Result, bail};
use async_trait::async_trait;
use proteus_contracts::{
    contracts::{
        ContextBuildOutcome, ExecutionAttribution, ExecutionRecorder, ModelCallOrigin,
        OperationOwner, ToolExecutionRecorder,
    },
    domain::{
        AgentTask, ExchangeId, ExecutionId, ThreadId, ToolCall, ToolCallResolution, ToolResult,
        TurnId,
    },
    model_standard::{CanonicalModelRequest, CanonicalModelResponse, ModelFailure},
    storage::journal::ModelRequestSummaryRecorded,
};

use crate::core::SessionStore;

use super::{
    ContextRequestRecorded, ContextResponseRecorded, JournalEntry, JournalRecord,
    ModelRequestRecorded, ModelResponseOutcome, ModelResponseRecorded, ToolCallRecordPhase,
    ToolCallRecorded, ToolResultRecorded,
};

// The journal already owns the messages. Limit extra diagnostic copies
// even while a conversation is still too short to fill its context window.
const MODEL_REQUEST_SUMMARY_MIN_BYTES: usize = 16 * 1024;
const MODEL_REQUEST_SUMMARY_MIN_MESSAGES: usize = 32;

fn model_request_entry(
    exchange_id: ExchangeId,
    origin: ModelCallOrigin,
    owner: OperationOwner,
    request: &CanonicalModelRequest,
    summarize: bool,
) -> Result<JournalEntry> {
    if summarize {
        let encoded_request_bytes = crate::json_size::exact_encoded_len(request)?;
        if encoded_request_bytes >= MODEL_REQUEST_SUMMARY_MIN_BYTES
            || request.messages.len() >= MODEL_REQUEST_SUMMARY_MIN_MESSAGES
        {
            return Ok(JournalEntry::ModelRequestSummaryRecorded(
                ModelRequestSummaryRecorded {
                    exchange_id,
                    origin,
                    owner,
                    model: request.model.clone(),
                    operation: request.operation,
                    limits: request.limits.clone(),
                    reasoning: request.reasoning.clone(),
                    message_count: request.messages.len(),
                    tool_count: request.tools.len(),
                    encoded_request_bytes,
                },
            ));
        }
    }
    Ok(JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
        exchange_id,
        origin,
        owner,
        request: request.clone(),
    }))
}

#[derive(Debug, Clone)]
pub struct SessionExecutionRecorder {
    store: SessionStore,
    attribution: ExecutionAttribution,
    pub(crate) live_usage:
        Option<std::sync::Arc<std::sync::Mutex<proteus_session_semantics::UsageProjection>>>,
}

impl SessionExecutionRecorder {
    pub fn for_turn(
        store: SessionStore,
        execution_id: ExecutionId,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Self {
        let attribution =
            ExecutionAttribution::for_turn(execution_id, store.session_id(), thread_id, turn_id);
        Self {
            store,
            attribution,
            live_usage: None,
        }
    }

    pub fn detached(store: SessionStore, execution_id: ExecutionId) -> Self {
        Self {
            store,
            attribution: ExecutionAttribution::detached(execution_id),
            live_usage: None,
        }
    }

    pub fn execution_id(&self) -> ExecutionId {
        self.attribution.execution_id
    }

    // Hook traces carry their own thread; only context and model entries use this binding.
    fn append(&self, entry: JournalEntry) -> impl Future<Output = Result<super::JournalRecord>> {
        self.store
            .append_execution_journal_entry(self.attribution, entry)
    }

    // Project only acknowledged model facts, never prompt or response bodies.
    async fn append_model(&self, entry: JournalEntry) -> Result<()> {
        let record = self.append(entry).await?;
        if let Some(usage) = &self.live_usage {
            usage.lock().expect("live usage").apply(&record);
        }
        Ok(())
    }

    fn record_model_outcome(
        &self,
        exchange_id: ExchangeId,
        outcome: ModelResponseOutcome,
    ) -> impl Future<Output = Result<()>> {
        self.append_model(JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id,
            outcome,
        }))
    }
}

#[async_trait]
impl ExecutionRecorder for SessionExecutionRecorder {
    async fn context_request_recorded(
        &self,
        invocation_id: uuid::Uuid,
        task: &AgentTask,
    ) -> Result<()> {
        self.append(JournalEntry::ContextRequestRecorded(
            ContextRequestRecorded {
                invocation_id,
                task: task.clone(),
            },
        ))
        .await
        .map(drop)
    }

    async fn context_response_recorded(
        &self,
        invocation_id: uuid::Uuid,
        outcome: &ContextBuildOutcome,
    ) -> Result<()> {
        self.append(JournalEntry::ContextResponseRecorded(
            ContextResponseRecorded {
                invocation_id,
                outcome: outcome.clone(),
            },
        ))
        .await
        .map(drop)
    }

    async fn hook_recorded(&self, trace: &crate::contracts::HookTrace) -> Result<()> {
        if trace.input.attribution.execution_id != self.attribution.execution_id
            || trace.input.attribution.agent.map(|agent| agent.session_id)
                != self.attribution.agent.map(|agent| agent.session_id)
            || trace.input.attribution.agent.map(|agent| agent.turn_id)
                != self.attribution.agent.map(|agent| agent.turn_id)
        {
            bail!("hook trace conflicts with its execution recorder owner");
        }
        let entry = super::context_trace::journal_entry(trace)?;
        self.store
            .append_execution_journal_entry(trace.input.attribution, entry)
            .await?;
        Ok(())
    }

    async fn model_request_recorded(
        &self,
        exchange_id: ExchangeId,
        origin: ModelCallOrigin,
        owner: OperationOwner,
        request: &CanonicalModelRequest,
    ) -> Result<()> {
        let summarize = self
            .store
            .storage_service()
            .supports_model_request_summary()
            && !std::env::var_os("PROTEUS_MODEL_REQUEST_TRACE").is_some_and(|mode| mode == "full");
        self.append_model(model_request_entry(
            exchange_id,
            origin,
            owner,
            request,
            summarize,
        )?)
        .await
    }

    async fn model_stream_event_recorded(
        &self,
        exchange_id: ExchangeId,
        event: &crate::model_standard::ModelStreamEvent,
    ) -> Result<()> {
        let crate::model_standard::ModelStreamEvent::MessageCompleted { message } = event else {
            return Ok(());
        };
        self.append(JournalEntry::ModelMessageRecorded(
            super::ModelMessageRecorded {
                exchange_id,
                message: message.clone(),
            },
        ))
        .await
        .map(drop)
    }

    async fn model_response_recorded(
        &self,
        exchange_id: ExchangeId,
        response: &CanonicalModelResponse,
    ) -> Result<()> {
        self.record_model_outcome(
            exchange_id,
            ModelResponseOutcome::Response {
                response: response.clone(),
            },
        )
        .await
    }

    async fn model_error_recorded(
        &self,
        exchange_id: ExchangeId,
        failure: &ModelFailure,
    ) -> Result<()> {
        self.record_model_outcome(
            exchange_id,
            ModelResponseOutcome::Error {
                failure: failure.clone(),
            },
        )
        .await
    }
}

#[derive(Debug, Clone)]
pub struct SessionToolExecutionRecorder {
    store: SessionStore,
}

impl SessionToolExecutionRecorder {
    pub fn new(store: SessionStore) -> Self {
        Self { store }
    }

    // Only clone the payload after verifying that the execution belongs here.
    fn prepare_append(
        &self,
        attribution: ExecutionAttribution,
        entry: impl FnOnce() -> JournalEntry,
    ) -> Result<impl Future<Output = Result<JournalRecord>> + '_> {
        if let Some(agent) = attribution.agent
            && self.store.session_id() != agent.session_id
        {
            bail!(
                "tool execution recorder belongs to session {}, received {}",
                self.store.session_id(),
                agent.session_id
            );
        }
        Ok(self
            .store
            .append_execution_journal_entry(attribution, entry()))
    }
}

#[async_trait]
impl ToolExecutionRecorder for SessionToolExecutionRecorder {
    async fn subagent_session_bound(
        &self,
        attribution: ExecutionAttribution,
        binding: &proteus_contracts::domain::SubagentSessionBinding,
    ) -> Result<()> {
        let append = self.prepare_append(attribution, || {
            JournalEntry::SubagentSessionBoundRecorded(binding.clone())
        })?;
        append.await.map(drop)
    }

    async fn tool_effect_recorded(
        &self,
        attribution: ExecutionAttribution,
        result: &ToolResult,
    ) -> Result<()> {
        let append = self.prepare_append(attribution, || {
            JournalEntry::ToolEffectRecorded(ToolResultRecorded {
                result: result.clone(),
            })
        })?;
        append.await.map(drop)
    }

    async fn tool_call_requested(
        &self,
        attribution: ExecutionAttribution,
        owner: OperationOwner,
        call: &ToolCall,
    ) -> Result<()> {
        let append = self.prepare_append(attribution, || {
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: call.clone(),
                phase: ToolCallRecordPhase::Requested { owner },
            })
        })?;
        append.await.map(drop)
    }

    async fn tool_call_resolved(
        &self,
        attribution: ExecutionAttribution,
        call: &ToolCall,
        resolution: &ToolCallResolution,
    ) -> Result<()> {
        let append = self.prepare_append(attribution, || {
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: call.clone(),
                phase: ToolCallRecordPhase::Resolved {
                    resolution: resolution.clone(),
                },
            })
        })?;
        append.await.map(drop)
    }

    async fn tool_approval_requested(
        &self,
        attribution: ExecutionAttribution,
        call: &ToolCall,
        reason: &str,
    ) -> Result<()> {
        let append = self.prepare_append(attribution, || {
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: call.clone(),
                phase: ToolCallRecordPhase::ApprovalRequested {
                    reason: reason.to_owned(),
                },
            })
        })?;
        append.await.map(drop)
    }

    async fn tool_result_recorded(
        &self,
        attribution: ExecutionAttribution,
        result: &ToolResult,
    ) -> Result<()> {
        let append = self.prepare_append(attribution, || {
            JournalEntry::ToolResultRecorded(ToolResultRecorded {
                result: result.clone(),
            })
        })?;
        append.await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use proteus_contracts::domain::{
        AgentTask, ToolCall, new_call_id, new_execution_id, new_session_id, new_thread_id,
        new_turn_id,
    };
    use serde_json::json;

    use super::*;

    #[test]
    fn large_request_summary_preserves_accounting_and_context_without_input() {
        use crate::{
            contracts::ModelContextObservation,
            domain::{ModelRef, new_exchange_id, new_record_id},
            model_standard::{CanonicalMessage, MessageRole, ModelFailureKind},
        };
        use proteus_session_semantics::{
            JournalValidationState, ModelContextProjection, UsageProjection,
        };

        let exchange_id = new_exchange_id();
        let mut request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "model"),
            vec![CanonicalMessage::text(
                MessageRole::User,
                "large fixture".repeat(MODEL_REQUEST_SUMMARY_MIN_BYTES / 10),
            )],
        );
        request.limits.max_input_tokens = Some(100_000);
        request.limits.max_output_tokens = Some(100);
        let entry = |request: &CanonicalModelRequest, summarize| {
            model_request_entry(
                exchange_id,
                ModelCallOrigin::Direct,
                OperationOwner::Workflow,
                request,
                summarize,
            )
            .unwrap()
        };
        let full = entry(&request, false);
        let JournalEntry::ModelRequestRecorded(retained) = &full else {
            panic!("expected full request");
        };
        assert_eq!(retained.request, request);
        let compact = entry(&request, true);
        let JournalEntry::ModelRequestSummaryRecorded(summary) = &compact else {
            panic!("expected a request summary");
        };
        assert_eq!(
            summary.encoded_request_bytes,
            serde_json::to_vec(&request).unwrap().len()
        );
        let compact_bytes = serde_json::to_vec(&compact).unwrap();
        assert!(compact_bytes.len() < 1024);
        assert_eq!(
            serde_json::from_slice::<JournalEntry>(&compact_bytes).unwrap(),
            compact
        );
        assert!(matches!(
            entry(
                &CanonicalModelRequest::new(request.model.clone(), Vec::new()),
                true
            ),
            JournalEntry::ModelRequestRecorded(_)
        ));

        let mut short = CanonicalModelRequest::new(request.model.clone(), Vec::new());
        for _ in 0..32 {
            short
                .messages
                .push(CanonicalMessage::text(MessageRole::User, "ok"));
        }
        assert!(
            crate::json_size::exact_encoded_len(&short).unwrap() < MODEL_REQUEST_SUMMARY_MIN_BYTES
        );
        assert!(matches!(
            entry(&short, true),
            JournalEntry::ModelRequestSummaryRecorded(_)
        ));
        assert!(matches!(
            entry(&short, false),
            JournalEntry::ModelRequestRecorded(_)
        ));

        let session_id = new_session_id();
        let thread_id = new_thread_id();
        let execution_id = new_execution_id();
        let turn_id = new_turn_id();
        let record = |session_seq, entry| JournalRecord {
            schema_version: super::super::JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq,
            timestamp_ms: 1,
            session_id,
            execution_id: Some(execution_id),
            thread_id: Some(thread_id),
            turn_id: Some(turn_id),
            entry,
        };
        let opening = record(
            1,
            JournalEntry::TurnOpened(crate::core::TurnOpened {
                intent: None,
                task: AgentTask::new("fixture", "/tmp".into()),
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: json!({}),
            }),
        );
        let response = record(
            3,
            JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id,
                outcome: ModelResponseOutcome::Error {
                    failure: ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "fixture"),
                },
            }),
        );
        let project = |request| {
            let records = [opening.clone(), record(2, request), response.clone()];
            JournalValidationState::validate_records(session_id, &records).unwrap();
            let mut context = ModelContextProjection::default();
            let mut usage = UsageProjection::default();
            for record in &records {
                context.apply(record);
                usage.apply(record);
            }
            (context.into_snapshot(), usage.into_snapshot(session_id))
        };
        let expected = project(full);
        assert_eq!(
            expected.0,
            [ModelContextObservation::ContextWindowExceeded {
                max_input_tokens: 100_000
            }]
        );
        assert_eq!(expected.1.requests[0].message_count, 1);
        assert_eq!(expected.1.requests[0].max_output_tokens, Some(100));
        assert_eq!(project(compact), expected);
    }

    #[tokio::test]
    async fn session_recorders_share_execution_owner_and_tools_keep_dynamic_threads() {
        let config_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let session_id = new_session_id();
        let execution_id = new_execution_id();
        let root_thread_id = new_thread_id();
        let child_thread_id = new_thread_id();
        let turn_id = new_turn_id();
        let store = SessionStore::new(
            crate::test_support::storage(std::path::Path::new(".")),
            config_dir.path(),
            workspace.path(),
            session_id,
        )
        .unwrap();
        store
            .append_execution_journal_entry(
                ExecutionAttribution::for_turn(execution_id, session_id, root_thread_id, turn_id),
                JournalEntry::TurnOpened(crate::core::TurnOpened {
                    intent: None,
                    task: AgentTask::new("record tools", workspace.path().to_path_buf()),
                    base_history_revision: 0,
                    module_epoch: 0,
                    config_snapshot: json!({}),
                }),
            )
            .await
            .unwrap();
        let model_recorder = SessionExecutionRecorder::for_turn(
            store.clone(),
            execution_id,
            root_thread_id,
            turn_id,
        );
        let recorder = SessionToolExecutionRecorder::new(store.clone());
        let root_attribution =
            ExecutionAttribution::for_turn(execution_id, session_id, root_thread_id, turn_id);
        let child_attribution =
            ExecutionAttribution::for_turn(execution_id, session_id, child_thread_id, turn_id);

        recorder
            .tool_call_requested(
                root_attribution,
                OperationOwner::Workflow,
                &ToolCall::new(new_call_id(), "root", json!({})),
            )
            .await
            .unwrap();
        recorder
            .tool_call_requested(
                child_attribution,
                OperationOwner::Workflow,
                &ToolCall::new(new_call_id(), "child", json!({})),
            )
            .await
            .unwrap();

        assert_eq!(model_recorder.execution_id(), execution_id);
        assert_eq!(
            store
                .load_records()
                .unwrap()
                .into_iter()
                .filter(|record| matches!(record.entry, JournalEntry::ToolCallRecorded(_)))
                .map(|record| record.thread_id)
                .collect::<Vec<_>>(),
            vec![Some(root_thread_id), Some(child_thread_id)]
        );
    }

    #[tokio::test]
    async fn detached_execution_recorder_persists_without_chat_identity() {
        let config_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let session_id = new_session_id();
        let execution_id = new_execution_id();
        let store = SessionStore::new(
            crate::test_support::storage(std::path::Path::new(".")),
            config_dir.path(),
            workspace.path(),
            session_id,
        )
        .unwrap();
        let recorder = SessionExecutionRecorder::detached(store.clone(), execution_id);
        let exchange_id = crate::domain::new_exchange_id();
        let request = crate::model_standard::CanonicalModelRequest::new(
            crate::domain::ModelRef::new("fake", "detached"),
            vec![crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "detached",
            )],
        );

        recorder
            .model_request_recorded(
                exchange_id,
                ModelCallOrigin::Direct,
                OperationOwner::Workflow,
                &request,
            )
            .await
            .unwrap();
        recorder
            .model_error_recorded(exchange_id, &ModelFailure::other("expected test error"))
            .await
            .unwrap();

        let records = store.load_projection().unwrap().records;
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| {
            record.execution_id == Some(execution_id)
                && record.thread_id.is_none()
                && record.turn_id.is_none()
        }));
    }

    #[tokio::test]
    async fn detached_tool_recorder_persists_without_chat_identity() {
        let config_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = SessionStore::new(
            crate::test_support::storage(std::path::Path::new(".")),
            config_dir.path(),
            workspace.path(),
            new_session_id(),
        )
        .unwrap();
        let execution_id = new_execution_id();
        let attribution = ExecutionAttribution::detached(execution_id);
        let recorder = SessionToolExecutionRecorder::new(store.clone());
        let call = ToolCall::new(new_call_id(), "detached_probe", json!({}));

        recorder
            .tool_call_requested(attribution, OperationOwner::Workflow, &call)
            .await
            .unwrap();
        recorder
            .tool_call_resolved(attribution, &call, &ToolCallResolution::Allowed)
            .await
            .unwrap();
        recorder
            .tool_result_recorded(
                attribution,
                &ToolResult::ok(call.id.clone(), "detached result"),
            )
            .await
            .unwrap();

        let records = store.load_projection().unwrap().records;
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| {
            record.execution_id == Some(execution_id)
                && record.thread_id.is_none()
                && record.turn_id.is_none()
        }));
    }
}
