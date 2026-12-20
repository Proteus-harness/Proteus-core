//! Canonical journal fact transitions, shared by cold validation and durable append.
use super::*;
use crate::journal::HistoryCapture;
use anyhow::ensure;

impl JournalValidationState {
    pub fn apply(&mut self, record: &JournalRecord) -> Result<()> {
        self.apply_with_blocks(record, None)
    }

    pub(super) fn apply_with_blocks(
        &mut self,
        record: &JournalRecord,
        decoded: Option<&JournalReadRecord>,
    ) -> Result<()> {
        self.require_new_record_id(record)?;

        match &record.entry {
            JournalEntry::HookInvoked(trace) => {
                let owner = self.require_execution_fact(record)?;
                crate::journal::hooks::validate_trace(record, trace)?;
                if let proteus_contracts::contracts::HookEvent::BeforeTool { call, .. } =
                    &trace.input.event
                {
                    let lifecycle = self.tool_calls.get_mut(&call.id).ok_or_else(|| {
                        anyhow::anyhow!("tool hook precedes requested call {}", call.id)
                    })?;
                    let lifecycle = Arc::make_mut(lifecycle);
                    if lifecycle.owner != Some(owner)
                        || lifecycle.call.as_ref() != Some(call)
                        || lifecycle.hook_reviewed
                        || lifecycle.approval_requested
                        || lifecycle.resolved
                    {
                        bail!("tool hook conflicts with requested call {}", call.id);
                    }
                    lifecycle.hook_reviewed = true;
                    if let Some(proteus_contracts::contracts::HookEvent::BeforeTool {
                        call, ..
                    }) = &trace.output
                    {
                        lifecycle.call = Some(call.clone());
                    }
                }
                for messages in crate::journal::hooks::model_messages(trace) {
                    self.check_message_content(messages, decoded, false)?;
                }
            }
            JournalEntry::TurnOpened(opened) => {
                self.capture = Default::default();
                self.capture_owner = None;
                let turn_id = required_turn_id(record)?;
                let thread_id = required_thread_id(record)?;
                let execution_id = required_execution_id(record)?;
                if self
                    .opened_turns
                    .insert(
                        turn_id,
                        TurnLifecycle {
                            root_thread_id: thread_id,
                            execution_id,
                            history_compactions: 0,
                        },
                    )
                    .is_some()
                {
                    bail!("turn {turn_id} was opened more than once");
                }
                if self.detached_executions.contains(&execution_id) {
                    bail!(
                        "detached execution {execution_id} cannot later be bound to turn {turn_id}"
                    );
                }
                if let Some(previous_turn) = self.execution_turns.insert(execution_id, turn_id) {
                    bail!(
                        "execution {execution_id} was already bound to turn {previous_turn}, cannot open turn {turn_id}"
                    );
                }
                if opened.base_history_revision != self.history_revision {
                    bail!(
                        "turn {turn_id} opened at history revision {}, current revision is {}",
                        opened.base_history_revision,
                        self.history_revision
                    );
                }
            }
            JournalEntry::HistoryMutated(mutation) => {
                self.validate_history_mutation(record, mutation, decoded)?;
                let mut appended = None;
                match mutation.mutation {
                    HistoryMutationKind::Append => {
                        validate_history_append(mutation)?;
                        self.note_explicit_append(mutation.messages.len());
                        Arc::make_mut(&mut self.history).extend(mutation.messages.iter().cloned());
                        appended = Some(mutation.messages.len());
                    }
                    HistoryMutationKind::Replace => {
                        self.prepare_history_replacement(mutation)?;
                        self.history = Arc::new(mutation.messages.clone());
                    }
                    HistoryMutationKind::Checkpoint
                    | HistoryMutationKind::CheckpointRebase { .. } => {
                        let owner = self.checkpoint_owner(record, &mutation.tool_results)?;
                        let proposal;
                        let messages = match mutation.mutation {
                            HistoryMutationKind::CheckpointRebase { prefix_len } => {
                                ensure!(
                                    mutation.compaction.is_none(),
                                    "checkpoint rebase cannot compact history"
                                );
                                ensure!(
                                    self.capture_owner == Some(owner),
                                    "checkpoint rebase belongs to a different turn"
                                );
                                ensure!(
                                    prefix_len > 0
                                        && prefix_len <= self.explicit_history_prefix_len,
                                    "checkpoint rebase elided a captured tool result"
                                );
                                let prefix = self.history.get(..prefix_len).ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "checkpoint rebase prefix exceeds current history"
                                    )
                                })?;
                                proposal = [prefix, &mutation.messages].concat();
                                &proposal
                            }
                            _ => &mutation.messages,
                        };
                        let (capture, history) = self.capture.rebase(
                            &self.history,
                            messages,
                            &mutation.tool_results,
                            mutation
                                .compaction
                                .as_ref()
                                .is_some_and(|report| report.changed),
                        )?;
                        if let HistoryMutationKind::CheckpointRebase { prefix_len } =
                            mutation.mutation
                        {
                            self.retain_prefix_ids(prefix_len);
                            appended = Some(history.len() - prefix_len);
                        }
                        self.capture = Arc::new(capture);
                        self.history = Arc::new(history);
                        self.capture_owner = Some(owner);
                        // Carried results remain implicit until the workflow drains them.
                        self.explicit_history_prefix_len = messages.len();
                    }
                    HistoryMutationKind::CheckpointSuffix { prefix_len } => {
                        ensure!(
                            mutation.compaction.is_none(),
                            "checkpoint suffix cannot compact history"
                        );
                        let owner = self.checkpoint_owner(record, &mutation.tool_results)?;
                        ensure!(
                            prefix_len <= self.explicit_history_prefix_len,
                            "checkpoint suffix elided a captured tool result"
                        );
                        let retained = self.history.get(prefix_len..).ok_or_else(|| {
                            anyhow::anyhow!("checkpoint suffix prefix exceeds current history")
                        })?;
                        let added = mutation.messages.strip_prefix(retained).ok_or_else(|| {
                            anyhow::anyhow!("checkpoint suffix changed current history")
                        })?;
                        let capture = self.capture.rebase_extension(
                            &self.history,
                            added,
                            &mutation.tool_results,
                        )?;
                        self.capture = Arc::new(capture);
                        self.capture_owner = Some(owner);
                        Arc::make_mut(&mut self.history).extend(added.iter().cloned());
                        self.explicit_history_prefix_len = self.history.len();
                        appended = Some(added.len());
                    }
                }
                self.check_active_ids(appended)?;
                self.finish_history_mutation(record, mutation);
            }
            JournalEntry::ContextRequestRecorded(request) => {
                let owner = self.require_execution_fact(record)?;
                self.context.request(request.invocation_id, owner)?;
            }
            JournalEntry::ContextResponseRecorded(response) => {
                let owner = self.require_execution_fact(record)?;
                self.context.response(response.invocation_id, owner)?;
            }
            JournalEntry::ModelRequestRecorded(request) => {
                let owner = self.require_execution_fact(record)?;
                self.check_message_content(&request.request.messages, decoded, false)?;
                self.register_model_request(request.exchange_id, owner)?;
            }
            JournalEntry::ModelRequestSummaryRecorded(request) => {
                let owner = self.require_execution_fact(record)?;
                self.register_model_request(request.exchange_id, owner)?;
            }
            JournalEntry::ModelMessageRecorded(item) => {
                let owner = self.require_execution_fact(record)?;
                if self.model_requests.get(&item.exchange_id) != Some(&owner)
                    || self.model_responses.contains(&item.exchange_id)
                {
                    bail!("completed model message has no active exchange with the same owner");
                }
                Self::validate_part_id_stability(
                    &mut self.known_parts,
                    std::slice::from_ref(&item.message),
                )?;
            }
            JournalEntry::ModelResponseRecorded(response) => {
                let owner = self.require_execution_fact(record)?;
                let Some(request_owner) = self.model_requests.get(&response.exchange_id) else {
                    bail!(
                        "model response {} has no preceding request",
                        response.exchange_id
                    );
                };
                if request_owner != &owner {
                    bail!(
                        "model response {} changed lifecycle owner",
                        response.exchange_id
                    );
                }
                if self.model_responses.insert(response.exchange_id).is_some() {
                    bail!("duplicate model exchange response {}", response.exchange_id);
                }
                if let crate::journal::types::ModelResponseOutcome::Response { response } =
                    &response.outcome
                {
                    Self::validate_part_id_stability(&mut self.known_parts, &response.messages)?;
                }
            }
            JournalEntry::ToolCallRecorded(tool) => {
                let owner = self.require_execution_fact(record)?;
                if matches!(
                    &tool.phase,
                    ToolCallRecordPhase::Requested {
                        owner: crate::contracts::OperationOwner::Workflow
                    }
                ) && record.thread_id.zip(record.turn_id) == self.capture_owner
                {
                    self.capture.validate_call(&tool.call)?;
                }
                let lifecycle =
                    Arc::make_mut(self.tool_calls.entry(tool.call.id.clone()).or_default());
                match &tool.phase {
                    ToolCallRecordPhase::Requested { .. } => {
                        if lifecycle.call.is_some() {
                            bail!("tool call {} was requested more than once", tool.call.id);
                        }
                        lifecycle.owner = Some(owner);
                        lifecycle.call = Some(tool.call.clone());
                    }
                    ToolCallRecordPhase::ApprovalRequested { .. } => {
                        let Some(requested) = lifecycle.call.as_ref() else {
                            bail!(
                                "tool call {} requested approval before it was recorded",
                                tool.call.id
                            );
                        };
                        if requested != &tool.call {
                            bail!("tool call {} changed before approval request", tool.call.id);
                        }
                        if lifecycle.owner != Some(owner) {
                            bail!("tool call {} changed lifecycle owner", tool.call.id);
                        }
                        if lifecycle.approval_requested {
                            bail!(
                                "tool call {} requested approval more than once",
                                tool.call.id
                            );
                        }
                        if lifecycle.resolved {
                            bail!(
                                "tool call {} requested approval after resolution",
                                tool.call.id
                            );
                        }
                        lifecycle.approval_requested = true;
                    }
                    ToolCallRecordPhase::Resolved { resolution } => {
                        let Some(requested) = lifecycle.call.as_ref() else {
                            bail!(
                                "tool call {} resolved before it was requested",
                                tool.call.id
                            );
                        };
                        if requested != &tool.call {
                            bail!(
                                "tool call {} changed between request and resolution",
                                tool.call.id
                            );
                        }
                        if lifecycle.owner != Some(owner) {
                            bail!("tool call {} changed lifecycle owner", tool.call.id);
                        }
                        if lifecycle.resolved {
                            bail!("tool call {} was resolved more than once", tool.call.id);
                        }
                        if resolution.requested_approval() != lifecycle.approval_requested {
                            bail!(
                                "tool call {} approval lifecycle does not match resolution {:?}",
                                tool.call.id,
                                resolution
                            );
                        }
                        lifecycle.permitted = resolution.permits_side_effect();
                        lifecycle.resolved = true;
                    }
                }
            }
            JournalEntry::ToolEffectRecorded(tool) => {
                let owner = self.require_execution_fact(record)?;
                let Some(lifecycle) = self.tool_calls.get_mut(&tool.result.call_id) else {
                    bail!("tool effect {} has no preceding call", tool.result.call_id);
                };
                let lifecycle = Arc::make_mut(lifecycle);
                let effects = self.pending_tool_effects.entry(owner).or_default();
                if !lifecycle.resolved
                    || lifecycle.owner != Some(owner)
                    || lifecycle.completed
                    || effects.contains_key(&tool.result.call_id)
                {
                    bail!(
                        "tool effect {} violates its call lifecycle",
                        tool.result.call_id
                    );
                }
                subagent::observe_result_binding(lifecycle, &tool.result)?;
                effects.insert(tool.result.call_id.clone(), Arc::new(tool.result.clone()));
            }
            JournalEntry::ToolResultRecorded(tool) => {
                let owner = self.require_execution_fact(record)?;
                let Some(lifecycle) = self.tool_calls.get_mut(&tool.result.call_id) else {
                    bail!("tool result {} has no preceding call", tool.result.call_id);
                };
                let lifecycle = Arc::make_mut(lifecycle);
                if !lifecycle.resolved {
                    bail!(
                        "tool result {} precedes call resolution",
                        tool.result.call_id
                    );
                }
                if lifecycle.owner != Some(owner) {
                    bail!(
                        "tool result {} changed lifecycle owner",
                        tool.result.call_id
                    );
                }
                if lifecycle.completed {
                    bail!("duplicate tool result {}", tool.result.call_id);
                }
                let effects = self.pending_tool_effects.get_mut(&owner);
                if let Some(actual) = effects
                    .as_deref()
                    .and_then(|effects| effects.get(&tool.result.call_id))
                    && (actual.ok != tool.result.ok
                        || actual.error != tool.result.error
                        || actual.content != tool.result.content)
                {
                    bail!("tool result changed its actual status/error/content");
                }
                subagent::observe_result_binding(lifecycle, &tool.result)?;
                lifecycle.completed = true;
                if let Some(effects) = effects {
                    effects.remove(&tool.result.call_id);
                    if effects.is_empty() {
                        self.pending_tool_effects.remove(&owner);
                    }
                }
                if record.thread_id.zip(record.turn_id) == self.capture_owner {
                    self.capture_tool_result(&tool.result)?;
                }
            }
            JournalEntry::SubagentSessionBoundRecorded(binding) => {
                self.validate_subagent_binding(record, binding)?;
            }
            JournalEntry::TurnSettled(settled) => {
                reject_execution_id(record)?;
                let (turn_id, turn) = self.require_root_turn(record)?;
                let owner = ExecutionFactOwner {
                    execution_id: turn.execution_id,
                    thread_id: record.thread_id,
                    turn_id: record.turn_id,
                };
                let capture_results = self.capture_owner == record.thread_id.zip(record.turn_id);
                if let Some(effects) = self.pending_tool_effects.remove(&owner) {
                    for (call_id, result) in &effects {
                        let call = self
                            .tool_calls
                            .get_mut(call_id)
                            .expect("recorded tool effect");
                        Arc::make_mut(call).completed = true;
                        if capture_results {
                            self.capture_tool_result(result)?;
                        }
                    }
                }
                if self.settled_turns.insert(turn_id).is_some() {
                    bail!("turn {turn_id} settled more than once");
                }
                if settled.status == crate::journal::types::TurnSettlementStatus::Canceled
                    && self.history_turn == Some(turn_id)
                    && let Some(message) = self.history.last()
                {
                    Arc::make_mut(&mut self.interrupted_turns).push(
                        proteus_contracts::contracts::WorkflowHistoryInterruption {
                            turn_id,
                            after_message_id: message.id,
                        },
                    );
                }
                if capture_results {
                    self.capture = Default::default();
                    self.capture_owner = None;
                }
            }
        }
        Ok(())
    }

    pub(super) fn require_new_record_id(&mut self, record: &JournalRecord) -> Result<()> {
        if self.record_ids.insert(record.record_id).is_some() {
            bail!("duplicate journal record_id {}", record.record_id);
        }
        Ok(())
    }

    pub(super) fn validate_history_mutation(
        &mut self,
        record: &JournalRecord,
        mutation: &super::super::types::HistoryMutated,
        decoded: Option<&JournalReadRecord>,
    ) -> Result<()> {
        reject_execution_id(record)?;
        if record.turn_id.is_some() {
            self.require_root_turn(record)?;
        }
        if mutation.previous_revision != self.history_revision {
            bail!(
                "history revision mismatch: record expects {}, current revision is {}",
                mutation.previous_revision,
                self.history_revision
            );
        }
        if mutation.new_revision != mutation.previous_revision.saturating_add(1) {
            bail!(
                "history revision must increment by one: {} -> {}",
                mutation.previous_revision,
                mutation.new_revision
            );
        }
        self.check_message_content(&mutation.messages, decoded, true)?;
        if !matches!(
            mutation.mutation,
            HistoryMutationKind::Checkpoint
                | HistoryMutationKind::CheckpointSuffix { .. }
                | HistoryMutationKind::CheckpointRebase { .. }
        ) && !mutation.tool_results.is_empty()
        {
            bail!("only a workflow checkpoint may bind tool results");
        }
        Ok(())
    }

    fn checkpoint_owner(
        &self,
        record: &JournalRecord,
        bindings: &[crate::contracts::WorkflowToolResultBinding],
    ) -> Result<(ThreadId, TurnId)> {
        let (turn_id, _) = self.require_root_turn(record)?;
        if bindings.iter().any(|binding| {
            self.known_parts.contains_key(&binding.part_id) && !self.capture.has_binding(binding)
        }) {
            bail!("checkpoint reuses a previously recorded result part identity");
        }
        Ok((required_thread_id(record)?, turn_id))
    }

    pub(super) fn prepare_history_replacement(
        &mut self,
        mutation: &super::super::types::HistoryMutated,
    ) -> Result<()> {
        self.capture = Default::default();
        self.capture_owner = None;
        if mutation
            .compaction
            .as_ref()
            .is_some_and(|report| !report.changed)
        {
            bail!("history replacement compaction report must be changed=true");
        }
        self.explicit_history_prefix_len = mutation.messages.len();
        Ok(())
    }

    pub(super) fn note_explicit_append(&mut self, count: usize) {
        if self.explicit_history_prefix_len == self.history.len() {
            self.explicit_history_prefix_len += count;
        }
    }

    pub(super) fn finish_history_mutation(
        &mut self,
        record: &JournalRecord,
        mutation: &super::super::types::HistoryMutated,
    ) {
        if mutation
            .compaction
            .as_ref()
            .is_some_and(|report| report.changed)
        {
            if let Some(turn_id) = record.turn_id {
                // require_root_turn above already validated this owner.
                self.opened_turns
                    .get_mut(&turn_id)
                    .expect("validated root turn")
                    .history_compactions += 1;
            }
            self.interrupted_turns = Arc::default();
        }
        self.history_revision = mutation.new_revision;
        self.history_turn = record.turn_id;
    }

    fn capture_tool_result(&mut self, result: &ToolResult) -> Result<()> {
        if let Some(index) =
            HistoryCapture::record_shared(&mut self.capture, &mut self.history, result)?
        {
            self.explicit_history_prefix_len = self.explicit_history_prefix_len.min(index);
            self.history_revision = self.history_revision.saturating_add(1);
            self.check_captured_active_ids(index)?;
            // Inserting a result leaves the retained parts unchanged.
            Self::validate_part_id_stability(
                &mut self.known_parts,
                &self.history[index..index + 1],
            )?;
        }
        Ok(())
    }
}

impl JournalValidationState {
    fn register_model_request(
        &mut self,
        exchange: crate::domain::ExchangeId,
        owner: ExecutionFactOwner,
    ) -> Result<()> {
        ensure!(
            self.model_requests.insert(exchange, owner).is_none(),
            "duplicate model exchange request {exchange}"
        );
        Ok(())
    }
}

pub(super) fn validate_history_append(
    mutation: &super::super::types::HistoryMutated,
) -> Result<()> {
    if mutation.messages.is_empty() {
        bail!("history append must contain at least one message");
    }
    if mutation.compaction.is_some() {
        bail!("history append cannot carry a compaction report");
    }
    Ok(())
}
