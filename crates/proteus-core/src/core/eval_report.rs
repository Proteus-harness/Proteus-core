use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::Result;

use crate::{
    core::{
        JournalEntry, JournalRecord, ModelResponseOutcome, ToolCallRecordPhase,
        TurnSettlementStatus, session_store::open_canonical_journal,
    },
    domain::{ToolCall, ToolCallResolution},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalReport {
    pub journal_path: PathBuf,
    pub records: usize,
    pub turns_started: usize,
    pub turns_finished: usize,
    pub turns_failed: usize,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub tool_failures: usize,
    pub approvals_requested: usize,
    pub approvals_resolved: usize,
    pub approvals_approved: usize,
    pub approvals_denied: usize,
    pub estimated_input_tokens: u64,
    pub provider_input_tokens: u64,
    pub provider_output_tokens: u64,
    pub changed_files: Vec<String>,
    pub duration_ms: Option<u64>,
    pub failure_reason: Option<String>,
}

impl EvalReport {
    pub fn succeeded(&self) -> bool {
        self.turns_started > 0
            && self.turns_finished == self.turns_started
            && self.turns_failed == 0
            && self.failure_reason.is_none()
    }
}

pub fn read_eval_report(
    storage: crate::core::StorageService,
    path: impl AsRef<Path>,
) -> Result<EvalReport> {
    let store = open_canonical_journal(storage, path.as_ref())?;
    tally_validated(store.journal_path(), |observe| {
        store.visit_validated_records(observe)
    })
}

fn tally_validated(
    path: PathBuf,
    scan: impl FnOnce(&mut dyn FnMut(JournalRecord)) -> Result<()>,
) -> Result<EvalReport> {
    let mut report = EvalReport {
        journal_path: path,
        records: 0,
        turns_started: 0,
        turns_finished: 0,
        turns_failed: 0,
        model_calls: 0,
        tool_calls: 0,
        tool_failures: 0,
        approvals_requested: 0,
        approvals_resolved: 0,
        approvals_approved: 0,
        approvals_denied: 0,
        estimated_input_tokens: 0,
        provider_input_tokens: 0,
        provider_output_tokens: 0,
        changed_files: Vec::new(),
        duration_ms: None,
        failure_reason: None,
    };
    let mut tally = EvalTally::default();
    let mut projection_error = None;
    scan(&mut |record| {
        // The full validator still takes precedence over a tally error.
        if projection_error.is_none() {
            projection_error = tally.observe(&mut report, record).err();
        }
    })?;
    if let Some(error) = projection_error {
        return Err(error);
    }
    tally.finish(&mut report);
    Ok(report)
}

#[derive(Default)]
struct EvalTally {
    timestamp_bounds_ms: Option<(i64, i64)>,
    changed_files: BTreeSet<String>,
    calls: BTreeMap<String, FileEffect>,
    effects_before_result: BTreeSet<String>,
}

impl EvalTally {
    fn remember_file_effect(&mut self, call: &ToolCall) {
        let effect = match call.name.as_str() {
            "write_file" => FileEffect::Write(
                call.args
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            ),
            "apply_patch" => FileEffect::Patch(
                call.args
                    .get("patch")
                    .or_else(|| call.args.get("input"))
                    .and_then(serde_json::Value::as_str)
                    .map(|patch| {
                        let mut paths = BTreeSet::new();
                        for path in patch_paths(patch) {
                            if !paths.contains(path) {
                                paths.insert(path.to_owned());
                            }
                        }
                        paths
                    })
                    .unwrap_or_default(),
            ),
            _ => {
                self.calls.remove(&call.id);
                return;
            }
        };
        self.calls.insert(call.id.clone(), effect);
    }

    fn observe(&mut self, report: &mut EvalReport, record: JournalRecord) -> Result<()> {
        report.records += 1;
        let time = record.timestamp_ms;
        let (first, last) = self.timestamp_bounds_ms.get_or_insert((time, time));
        *first = (*first).min(time);
        *last = (*last).max(time);

        match &record.entry {
            JournalEntry::ContextRequestRecorded(_) | JournalEntry::ContextResponseRecorded(_) => {}
            JournalEntry::TurnOpened(_) => report.turns_started += 1,
            JournalEntry::ModelRequestRecorded(model) => {
                report.model_calls += 1;
                let bytes = crate::json_size::exact_encoded_len(&model.request)?;
                report.estimated_input_tokens = report
                    .estimated_input_tokens
                    .saturating_add((bytes / 4).max(1) as u64);
            }
            JournalEntry::ModelRequestSummaryRecorded(model) => {
                report.model_calls += 1;
                report.estimated_input_tokens = report
                    .estimated_input_tokens
                    .saturating_add((model.encoded_request_bytes / 4).max(1) as u64);
            }
            JournalEntry::ModelResponseRecorded(model) => {
                if let ModelResponseOutcome::Response { response } = &model.outcome
                    && let Some(usage) = &response.usage
                {
                    report.provider_input_tokens = report
                        .provider_input_tokens
                        .saturating_add(u64::from(usage.input_tokens));
                    report.provider_output_tokens = report
                        .provider_output_tokens
                        .saturating_add(u64::from(usage.output_tokens));
                }
            }
            JournalEntry::ToolCallRecorded(tool) => match &tool.phase {
                ToolCallRecordPhase::Requested { .. } => {
                    report.tool_calls += 1;
                    self.remember_file_effect(&tool.call);
                }
                ToolCallRecordPhase::ApprovalRequested { .. } => {
                    report.approvals_requested += 1;
                }
                ToolCallRecordPhase::Resolved { resolution } => {
                    if resolution.permits_side_effect() {
                        self.remember_file_effect(&tool.call);
                    }
                    if resolution.requested_approval() {
                        report.approvals_resolved += 1;
                        match resolution {
                            ToolCallResolution::Approved => report.approvals_approved += 1,
                            ToolCallResolution::ApprovalDenied { .. } => {
                                report.approvals_denied += 1
                            }
                            _ => {}
                        }
                    }
                }
            },
            JournalEntry::ToolEffectRecorded(tool) | JournalEntry::ToolResultRecorded(tool) => {
                let call_id = &tool.result.call_id;
                let terminal = matches!(record.entry, JournalEntry::ToolResultRecorded(_));
                let first = if terminal {
                    !self.effects_before_result.remove(call_id)
                } else {
                    self.effects_before_result.insert(call_id.clone())
                };
                if first && !tool.result.ok {
                    report.tool_failures += 1;
                }
                if tool.result.ok
                    && let Some(call) = self.calls.get(call_id)
                {
                    call.record(&mut self.changed_files, &tool.result.metadata);
                }
                if terminal {
                    // The validator forbids further effects for a completed call.
                    self.calls.remove(call_id);
                }
            }
            JournalEntry::TurnSettled(settled) => {
                report.turns_finished += 1;
                let failed = settled.status != TurnSettlementStatus::Success;
                report.turns_failed += usize::from(failed);
                if failed && report.failure_reason.is_none() {
                    report.failure_reason = settled
                        .error
                        .clone()
                        .or_else(|| Some(format!("turn settled with status {:?}", settled.status)));
                }
            }
            JournalEntry::HistoryMutated(_)
            | JournalEntry::SubagentSessionBoundRecorded(_)
            | JournalEntry::ModelMessageRecorded(_)
            | JournalEntry::HookInvoked(_) => {}
        }
        Ok(())
    }

    fn finish(self, report: &mut EvalReport) {
        let unfinished = report.turns_started - report.turns_finished;
        report.turns_failed += unfinished;
        if unfinished > 0 && report.failure_reason.is_none() {
            report.failure_reason = Some(format!("{unfinished} unfinished turn(s)"));
        }
        report.duration_ms = duration_ms(self.timestamp_bounds_ms);
        report.changed_files = self.changed_files.into_iter().collect();
    }
}

fn duration_ms(bounds: Option<(i64, i64)>) -> Option<u64> {
    bounds.map(|(first, last)| last.abs_diff(first))
}

enum FileEffect {
    Write(Option<String>),
    Patch(BTreeSet<String>),
}

impl FileEffect {
    fn record(&self, changed_files: &mut BTreeSet<String>, metadata: &serde_json::Value) {
        match self {
            Self::Write(path) => {
                if let Some(path) = metadata
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| path.as_deref())
                    && !changed_files.contains(path)
                {
                    changed_files.insert(path.to_owned());
                }
            }
            Self::Patch(paths) => {
                for path in paths {
                    if !changed_files.contains(path) {
                        changed_files.insert(path.clone());
                    }
                }
            }
        }
    }
}

fn patch_paths(patch: &str) -> impl Iterator<Item = &str> {
    patch
        .lines()
        .filter_map(|line| {
            line.strip_prefix("*** Add File: ")
                .or_else(|| line.strip_prefix("*** Update File: "))
                .or_else(|| line.strip_prefix("*** Delete File: "))
                .or_else(|| line.strip_prefix("*** Move to: "))
        })
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::core::SessionStore;
    use crate::{
        contracts::{ExecutionAttribution, ModelCallOrigin},
        core::{
            ModelRequestRecorded, ModelResponseRecorded, ToolCallRecorded, ToolResultRecorded,
            TurnOpened, TurnSettled,
        },
        domain::{
            AgentOutput, AgentTask, ModelRef, ToolCallResolution, ToolResult, new_call_id,
            new_exchange_id, new_execution_id, new_session_id, new_thread_id, new_turn_id,
        },
        model_standard::{
            CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, FinishReason,
            MessageRole, TokenUsage,
        },
    };

    #[test]
    fn duration_spans_the_full_signed_timestamp_range() {
        assert_eq!(duration_ms(None), None);
        assert_eq!(duration_ms(Some((-1, -1))), Some(0));
        assert_eq!(duration_ms(Some((i64::MIN, i64::MAX))), Some(u64::MAX));
    }

    #[tokio::test]
    async fn report_retires_file_facts_only_after_the_terminal_result() {
        let config_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = SessionStore::new(
            crate::test_support::storage(workspace.path()),
            config_dir.path(),
            workspace.path(),
            new_session_id(),
        )
        .unwrap();
        let owner = ExecutionAttribution::detached(new_execution_id());
        for ok in [true, false] {
            let call = ToolCall::new(new_call_id(), "write_file", json!({"path":"input.rs"}));
            for phase in [
                ToolCallRecordPhase::Requested {
                    owner: crate::contracts::OperationOwner::Workflow,
                },
                ToolCallRecordPhase::Resolved {
                    resolution: ToolCallResolution::Allowed,
                },
            ] {
                store
                    .append_execution_journal_entry(
                        owner,
                        JournalEntry::ToolCallRecorded(ToolCallRecorded {
                            call: call.clone(),
                            phase,
                        }),
                    )
                    .await
                    .unwrap();
            }
            let mut result = if ok {
                ToolResult::ok(call.id.clone(), "written")
            } else {
                ToolResult::error(call.id.clone(), "fixture failure")
            };
            result.metadata = json!({"path":"from-effect.rs"});
            store
                .append_execution_journal_entry(
                    owner,
                    JournalEntry::ToolEffectRecorded(ToolResultRecorded {
                        result: result.clone(),
                    }),
                )
                .await
                .unwrap();
            result.metadata = json!({"path":"from-result.rs"});
            store
                .append_execution_journal_entry(
                    owner,
                    JournalEntry::ToolResultRecorded(ToolResultRecorded { result }),
                )
                .await
                .unwrap();
        }
        let report = read_eval_report(store.storage_service(), store.session_dir()).unwrap();
        assert_eq!(report.tool_calls, 2);
        assert_eq!(report.tool_failures, 1);
        assert_eq!(report.changed_files, ["from-effect.rs", "from-result.rs"]);
    }

    #[tokio::test]
    async fn report_uses_canonical_journal_records() {
        let config_dir = tempfile::tempdir().expect("config");
        let workspace = tempfile::tempdir().expect("workspace");
        let store = SessionStore::new(
            crate::test_support::storage(workspace.path()),
            config_dir.path(),
            workspace.path(),
            new_session_id(),
        )
        .expect("store");
        let thread_id = new_thread_id();
        let turn_id = new_turn_id();
        let attribution = ExecutionAttribution::for_turn(
            new_execution_id(),
            store.session_id(),
            thread_id,
            turn_id,
        );
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::TurnOpened(TurnOpened {
                    intent: None,
                    task: AgentTask::new("edit", workspace.path().to_path_buf()),
                    base_history_revision: 0,
                    module_epoch: 0,
                    config_snapshot: json!({}),
                }),
            )
            .await
            .expect("turn opened");
        let exchange_id = new_exchange_id();
        let request = CanonicalModelRequest::new(
            ModelRef::new("fake", "model"),
            vec![CanonicalMessage::text(
                MessageRole::User,
                "edit \"ключ\"\n🦀\\tail",
            )],
        );
        let estimated_input_tokens = (serde_json::to_vec(&request).unwrap().len() / 4).max(1);
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                    owner: crate::contracts::OperationOwner::Workflow,
                    exchange_id,
                    origin: ModelCallOrigin::Direct,
                    request,
                }),
            )
            .await
            .expect("model request");
        let response = CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "done"),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_usage(TokenUsage::new(120, 30));
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                    exchange_id,
                    outcome: ModelResponseOutcome::Response { response },
                }),
            )
            .await
            .expect("model response");
        let call = ToolCall::new(
            new_call_id(),
            "write_file",
            json!({ "path": "src/output.rs" }),
        );
        for phase in [
            ToolCallRecordPhase::Requested {
                owner: crate::contracts::OperationOwner::Workflow,
            },
            ToolCallRecordPhase::ApprovalRequested {
                reason: "write".to_owned(),
            },
            ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::Approved,
            },
        ] {
            if matches!(phase, ToolCallRecordPhase::ApprovalRequested { .. }) {
                use crate::contracts::{
                    HookEvent, HookInput, HookResponse, HookStep, HookStepOutcome, HookTrace,
                };
                let input = HookInput {
                    conversation: None,
                    attribution,
                    cwd: workspace.path().into(),
                    event: HookEvent::BeforeTool {
                        call: call.clone(),
                        spec: Some(crate::domain::ToolSpec::new(
                            "write_file",
                            "fixture",
                            json!({"type":"object"}),
                            crate::domain::ToolSafety::WritesFiles,
                        )),
                        blocked: None,
                    },
                };
                let response = HookResponse::ToolArguments {
                    args: json!({"path":"src/effective.rs"}),
                };
                let output =
                    crate::contracts::apply_hook_response(&input.event, &response).unwrap();
                store
                    .append_execution_journal_entry(
                        attribution,
                        JournalEntry::HookInvoked(HookTrace {
                            owner: crate::contracts::OperationOwner::Workflow,
                            input,
                            steps: vec![HookStep {
                                invocation_id: uuid::Uuid::new_v4(),
                                module_id: "fixture".into(),
                                outcome: HookStepOutcome::Accepted { response },
                            }],
                            output: Some(output),
                        }),
                    )
                    .await
                    .expect("canonical argument rewrite");
            }
            store
                .append_execution_journal_entry(
                    attribution,
                    JournalEntry::ToolCallRecorded(ToolCallRecorded {
                        call: if !matches!(phase, ToolCallRecordPhase::Requested { .. }) {
                            let mut effective = call.clone();
                            effective.args = json!({ "path": "src/effective.rs" });
                            effective
                        } else {
                            call.clone()
                        },
                        phase,
                    }),
                )
                .await
                .expect("tool call phase");
        }
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::ToolResultRecorded(ToolResultRecorded {
                    result: ToolResult::ok(call.id, "written"),
                }),
            )
            .await
            .expect("tool result");
        store
            .append_journal_entry(
                thread_id,
                Some(turn_id),
                JournalEntry::TurnSettled(TurnSettled {
                    status: TurnSettlementStatus::Success,
                    output: Some(AgentOutput::text("done")),
                    error: None,
                }),
            )
            .await
            .expect("turn settled");

        let report =
            read_eval_report(store.storage_service(), store.session_dir()).expect("report");

        assert!(report.succeeded());
        assert_eq!(report.records, 9);
        assert_eq!(report.turns_started, 1);
        assert_eq!(report.turns_finished, 1);
        assert_eq!(report.model_calls, 1);
        assert_eq!(report.tool_calls, 1);
        assert_eq!(report.approvals_requested, 1);
        assert_eq!(report.approvals_resolved, 1);
        assert_eq!(report.approvals_approved, 1);
        assert_eq!(report.estimated_input_tokens, estimated_input_tokens as u64);
        assert_eq!(report.provider_input_tokens, 120);
        assert_eq!(report.provider_output_tokens, 30);
        assert_eq!(report.changed_files, vec!["src/effective.rs"]);
        assert_eq!(report.journal_path, store.journal_path());
    }

    #[tokio::test]
    async fn unfinished_turn_is_reported_as_failure() {
        let config_dir = tempfile::tempdir().expect("config");
        let workspace = tempfile::tempdir().expect("workspace");
        let store = SessionStore::new(
            crate::test_support::storage(workspace.path()),
            config_dir.path(),
            workspace.path(),
            new_session_id(),
        )
        .expect("store");
        let turn_id = new_turn_id();
        let thread_id = new_thread_id();
        let attribution = ExecutionAttribution::for_turn(
            new_execution_id(),
            store.session_id(),
            thread_id,
            turn_id,
        );
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::TurnOpened(TurnOpened {
                    intent: None,
                    task: AgentTask::new("crash", workspace.path().to_path_buf()),
                    base_history_revision: 0,
                    module_epoch: 0,
                    config_snapshot: json!({}),
                }),
            )
            .await
            .expect("turn opened");

        let report =
            read_eval_report(store.storage_service(), store.journal_path()).expect("report");

        assert!(!report.succeeded());
        assert_eq!(report.turns_failed, 1);
        assert_eq!(
            report.failure_reason.as_deref(),
            Some("1 unfinished turn(s)")
        );
    }
}
