//! Ordered host-owned hook execution and durable accepted boundary facts.
use super::{cancellation::cancel_and_settle, config::HookSubscriptions};
use crate::{
    contracts::{
        CancellationToken, ExecutionHooks, ExecutionRecorder, ExecutionScope, HookEvent,
        HookEventKind, HookHandler, HookInput, HookResponse, HookStep, HookStepOutcome, HookTrace,
        Model, apply_hook_response, apply_hook_response_owned, validate_hook_response,
    },
    core::{ModelService, model_service::shape_request},
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::sync::{Arc, OnceLock, atomic::Ordering};
use tokio::time::{Duration, Instant, sleep_until};

const TURN_SETTLED_HOOK_BUDGET: Duration = Duration::from_secs(5);

mod excerpt;
mod history;

enum HookModel {
    Legacy(Arc<ModelService>),
    Adapter(Arc<dyn Model>),
}

impl HookModel {
    fn adapter(&self) -> &dyn Model {
        match self {
            Self::Legacy(service) => service.adapter(),
            Self::Adapter(adapter) => adapter.as_ref(),
        }
    }
}

pub struct RuntimeHookChain {
    handlers: Vec<(String, Arc<dyn HookHandler>)>,
    subscriptions: Option<Arc<HookSubscriptions>>,
    scope: ExecutionScope,
    recorder: Arc<dyn ExecutionRecorder>,
    model: Option<HookModel>,
    operations: OnceLock<super::extension_operations::ExtensionOperations>,
    full_trace: bool,
    history: OnceLock<history::IndexedHistory>,
}
impl HookSubscriptions {
    pub(super) fn has_subscriber(
        &self,
        handlers: &[(String, Arc<dyn HookHandler>)],
        kind: HookEventKind,
    ) -> bool {
        handlers.iter().any(|(id, _)| self.includes(id, kind))
    }
}

impl RuntimeHookChain {
    pub fn new(
        handlers: Vec<(String, Arc<dyn HookHandler>)>,
        scope: ExecutionScope,
        recorder: Arc<dyn ExecutionRecorder>,
        model_service: Option<Arc<ModelService>>,
    ) -> Self {
        Self {
            handlers,
            subscriptions: None,
            scope,
            recorder,
            model: model_service.map(HookModel::Legacy),
            operations: OnceLock::new(),
            full_trace: std::env::var_os("PROTEUS_HOOK_TRACE").is_some_and(|mode| mode == "full"),
            history: OnceLock::new(),
        }
    }
    pub(super) fn with_adapter(mut self, adapter: Option<Arc<dyn Model>>) -> Self {
        self.model = adapter.map(HookModel::Adapter);
        self
    }

    pub(crate) fn with_subscriptions(mut self, subscriptions: Arc<HookSubscriptions>) -> Self {
        self.subscriptions = Some(subscriptions);
        self
    }
    fn receives(&self, id: &str, event: HookEventKind) -> bool {
        self.subscriptions
            .as_deref()
            .is_none_or(|subscriptions| subscriptions.includes(id, event))
    }

    async fn record_trace(&self, trace: &mut HookTrace) -> Result<()> {
        if let Some(history) = self.history.get() {
            history.restore_event(&mut trace.input.event)?;
            if let Some(output) = &mut trace.output {
                history.restore_event(output)?;
            }
        }
        if !self.full_trace {
            // The conversation is auxiliary read-only input. Validation uses the
            // boundary event and its accepted responses.
            trace.input.conversation = None;
        }
        self.recorder.hook_recorded(trace).await
    }

    pub(crate) fn bind_operations(
        &self,
        operations: super::extension_operations::ExtensionOperations,
    ) {
        assert!(
            self.operations.set(operations).is_ok(),
            "hook operations already bound"
        );
    }
}
#[async_trait]
impl ExecutionHooks for RuntimeHookChain {
    async fn project_history(
        &self,
        attribution: crate::contracts::ExecutionAttribution,
        cwd: &std::path::Path,
        revision: u64,
        rows: &mut [crate::model_standard::CanonicalMessage],
        interruptions: &[crate::contracts::WorkflowHistoryInterruption],
    ) -> Result<bool> {
        self.select_prefix(attribution, cwd, revision, rows, interruptions)
            .await
    }

    fn project_history_ack(
        &self,
        messages: &mut [crate::model_standard::CanonicalMessage],
    ) -> Result<()> {
        if let Some(bound) = self.history.get() {
            bound.project(messages)?;
        }
        Ok(())
    }

    fn restore_history(
        &self,
        messages: &mut [crate::model_standard::CanonicalMessage],
    ) -> Result<()> {
        if let Some(bound) = self.history.get() {
            bound.restore(messages)?;
        }
        Ok(())
    }

    fn is_active(&self) -> bool {
        !self.handlers.is_empty()
    }
    fn is_active_for(&self, event: HookEventKind) -> bool {
        self.subscriptions.as_deref().map_or_else(
            || !self.handlers.is_empty(),
            |subscriptions| subscriptions.has_subscriber(&self.handlers, event),
        )
    }
    fn needs_conversation(&self, event: HookEventKind) -> bool {
        self.handlers
            .iter()
            .any(|(id, handler)| self.receives(id, event) && handler.needs_conversation())
    }

    async fn apply(&self, input: HookInput) -> Result<HookEvent> {
        if input.attribution.execution_id != self.scope.execution_id {
            anyhow::bail!("hook attribution conflicts with bound execution scope");
        }
        let kind = input.event.kind();
        let indexed = self.check_refs(&input)?;
        // An unsubscribed boundary has no hook decision to journal. Keep the
        // scope check above even when the event can be returned unchanged.
        let Some(last) = self
            .handlers
            .iter()
            .rposition(|(id, _)| self.receives(id, kind))
        else {
            return Ok(input.event);
        };
        let notification = kind.is_notification();
        let cleanup = matches!(&input.event, HookEvent::TurnSettled { .. });
        let cancellation = if cleanup {
            CancellationToken::new()
        } else {
            super::model_call_scope::operation_cancellation(&self.scope.cancellation).child_token()
        };
        let deadline = cleanup.then(|| Instant::now() + TURN_SETTLED_HOOK_BUDGET);
        let stop = async {
            if let Some(deadline) = deadline {
                sleep_until(deadline).await;
                "turn_settled hook chain timed out"
            } else {
                cancellation.cancelled().await;
                "hook execution canceled"
            }
        };
        tokio::pin!(stop);
        let mut accepted = None;
        // Tool review participates in the persisted tool lifecycle, even if
        // the original call was accepted. Settlement confirms cleanup delivery.
        let mut record = self.full_trace
            || matches!(kind, HookEventKind::BeforeTool | HookEventKind::TurnSettled);
        let mut trace = HookTrace {
            owner: super::model_call_scope::current_operation_owner(),
            input,
            steps: vec![],
            output: None,
        };
        for (index, (module_id, handler)) in self.handlers[..=last].iter().enumerate() {
            if !self.receives(module_id, kind) {
                continue;
            }
            let event = accepted.as_ref().unwrap_or(&trace.input.event);
            let mut invocation = HookInput {
                event: event.clone(),
                attribution: trace.input.attribution,
                cwd: trace.input.cwd.clone(),
                conversation: if !handler.needs_conversation() {
                    None
                } else if index == last && !self.full_trace {
                    // Only full traces retain the snapshot after the last subscriber.
                    trace.input.conversation.take()
                } else {
                    trace.input.conversation.clone()
                },
            };
            if matches!(
                kind,
                HookEventKind::BeforeModel | HookEventKind::BeforeContext
            ) && handler.projects_model_context()
                && invocation.attribution.agent.is_some()
            {
                let registry = self
                    .operations
                    .get()
                    .and_then(|ops| ops.tools.binding().terminal_registry());
                terminal_hint(&mut invocation.event, registry).await;
                // This is a recording capability, not a workflow setting. A
                // hook must not excerpt tool output on a host that would have
                // to journal the full original prompt on every model step.
                excerpt::advertise(&mut invocation.event);
                // Only this handler's scratch copy sees the host's recording
                // capability. Older hosts count all insertions against three
                // slots and would journal the entire unprojected prompt.
                if let HookEvent::BeforeModel { request, origin } = &mut invocation.event
                    && (request.metadata.is_null() || request.metadata.is_object())
                {
                    request.metadata["proteus/per_result_projection_v1"] = true.into();
                    // A workflow cannot supply a historical receipt. Only the
                    // recorder sees the accepted responses and the admitted cut.
                    let key = crate::contracts::MODEL_STEPS_KEY;
                    request.metadata.as_object_mut().unwrap().remove(key);
                    if *origin == crate::contracts::ModelCallOrigin::Direct
                        && request.operation == crate::model_standard::ModelOperation::Complete
                        && let Some(steps) = self.recorder.model_steps(&request.messages).await
                    {
                        request.metadata[key] = serde_json::to_value(steps)?;
                    }
                }
            }
            let invocation_id = uuid::Uuid::new_v4();
            let host = Arc::new(super::extension_operations::InvocationOperations {
                operations: self.operations.get().cloned(),
                frame: super::model_call_scope::OperationFrame::new(
                    crate::contracts::OperationOwner::Hook { invocation_id },
                    super::model_call_scope::current_tool_lineage(),
                    cancellation.child_token(),
                ),
                cwd: trace.input.cwd.clone(),
                model_allowed: !notification,
                tools_allowed: !notification
                    && !matches!(
                        event,
                        HookEvent::BeforeTool { .. } | HookEvent::AfterTool { .. }
                    ),
                started_child: Default::default(),
            });
            let outcome = if cancellation.is_cancelled() {
                Err(anyhow!("hook execution canceled"))
            } else {
                let invocation = host
                    .frame
                    .clone()
                    .scope(handler.invoke(invocation, host.clone()));
                tokio::pin!(invocation);
                tokio::select! {
                    biased;
                    reason = &mut stop => {
                        cancel_and_settle(&cancellation, &mut invocation).await;
                        Err(anyhow!(reason))
                    },
                    result = &mut invocation => result,
                }
            };
            // A final diagnostics-only step has no trace or downstream
            // subscriber to preserve the original for. Keep both history
            // buffers in place. Errors still take the normal recording path.
            record |= host.started_child.load(Ordering::Relaxed);
            if let Some(bound) = indexed {
                if matches!(outcome, Ok(HookResponse::RequireHistory)) {
                    anyhow::ensure!(
                        !record && trace.steps.is_empty() && accepted.is_none(),
                        "cannot retry a hook after side effects"
                    );
                    // Retry only this read-only projection, never the workflow
                    // or its tools. Preserve the private prefix on an unchanged
                    // preparation; a real compaction returns canonical material.
                    let mut full = trace.input.clone();
                    bound.restore_event(&mut full.event)?;
                    let mut retry = self.apply(full).await?;
                    if let (
                        HookEvent::BeforeContext { input, output, .. },
                        HookEvent::BeforeContext {
                            input: original, ..
                        },
                    ) = (&mut retry, trace.input.event)
                    {
                        if !output.changed {
                            output.messages.clone_from(&original.messages);
                        }
                        *input = original;
                    }
                    return Ok(retry);
                }
                if let Ok(response) = &outcome {
                    match response {
                        HookResponse::ContextPreparationDiagnostics { .. }
                        | HookResponse::Continue
                            if kind == HookEventKind::BeforeContext && !record => {}
                        HookResponse::ModelContext { messages, .. }
                            if kind == HookEventKind::BeforeModel =>
                        {
                            bound.check_model_output(messages)?;
                        }
                        _ => anyhow::bail!("indexed hook did not resolve its history"),
                    }
                }
            }
            if index == last
                && !record
                && accepted.is_none()
                && let Ok(HookResponse::ContextPreparationDiagnostics { diagnostics }) = &outcome
                && let HookEvent::BeforeContext { input, output, .. } = &mut trace.input.event
                && crate::contracts::apply_preparation_diagnostics(input, output, diagnostics)
                    .is_ok()
            {
                return Ok(trace.input.event);
            }
            let validated = outcome.and_then(|response| {
                // A no-op contribution retains the accepted event. Model
                // boundaries still run canonical request shaping below.
                let unchanged = matches!(response, HookResponse::Continue);
                if unchanged && kind != HookEventKind::BeforeModel {
                    return Ok((response, None));
                }
                // Parts removed by an earlier contribution remain immutable at this boundary.
                let check_original = accepted.is_some()
                    && matches!(
                        response,
                        crate::contracts::HookResponse::ModelContext { .. }
                            | crate::contracts::HookResponse::ToolSelection { .. }
                    );
                if check_original {
                    validate_hook_response(&trace.input.event, &response)?;
                }
                // These contributions stop on failure. Only the original input
                // and the steps are recorded, so the current event can move.
                let next = if (matches!(
                    kind,
                    HookEventKind::BeforeContext | HookEventKind::BeforeModel
                ) || check_original)
                    && let Some(scratch) = accepted.take()
                {
                    apply_hook_response_owned(scratch, &response)?
                } else {
                    apply_hook_response(accepted.as_ref().unwrap_or(&trace.input.event), &response)?
                };
                let next = match next {
                    HookEvent::BeforeModel { origin, request } => HookEvent::BeforeModel {
                        origin,
                        request: shape_request(
                            self.model
                                .as_ref()
                                .ok_or_else(|| anyhow!("no model is configured"))?
                                .adapter(),
                            request,
                        )?,
                    },
                    other => other,
                };
                Ok((response, Some(next)))
            });
            match validated {
                Ok((response, next)) => {
                    // A single request-only projection already has a durable
                    // outcome in the request journal entry. Preserve intermediate
                    // decisions when multiple handlers shape the same request.
                    if !record
                        && !matches!(
                            response,
                            HookResponse::Continue
                                | HookResponse::ContextPreparationDiagnostics { .. }
                        )
                    {
                        record = !(index == last
                            && trace.steps.is_empty()
                            && handler.projects_model_context()
                            && request_projection(&trace.input.event, &response));
                    }
                    trace.steps.push(HookStep {
                        invocation_id,
                        module_id: module_id.clone(),
                        outcome: HookStepOutcome::Accepted { response },
                    });
                    if let Some(next) = next {
                        accepted = Some(next);
                    }
                    if matches!(
                        accepted.as_ref().unwrap_or(&trace.input.event),
                        HookEvent::BeforeTool {
                            blocked: Some(_),
                            ..
                        } | HookEvent::BeforeStop {
                            continuation: Some(_),
                            ..
                        }
                    ) {
                        break;
                    }
                }
                Err(error) => {
                    record = true;
                    // Replay reproduces this complete canonical failure without rebuilding
                    // process/adapter error sources.
                    let model_failure = error
                        .downcast_ref::<crate::model_standard::ModelFailure>()
                        .cloned();
                    let error = match &model_failure {
                        Some(failure) => anyhow::Error::new(failure.clone()),
                        None => anyhow!(format!("{error:#}")),
                    };
                    trace.steps.push(HookStep {
                        invocation_id,
                        module_id: module_id.clone(),
                        outcome: HookStepOutcome::Failed {
                            message: error.to_string(),
                            model_failure,
                        },
                    });
                    if !notification {
                        // A failed chain records the input and steps, never its scratch output.
                        drop(accepted);
                        self.record_trace(&mut trace).await?;
                        return Err(error);
                    }
                    if cleanup && cancellation.is_cancelled() {
                        break;
                    }
                }
            }
        }
        if !record {
            return Ok(accepted.unwrap_or(trace.input.event));
        }
        trace.output = Some(accepted.unwrap_or_else(|| trace.input.event.clone()));
        self.record_trace(&mut trace).await?;
        Ok(trace.output.expect("completed hook trace has an output"))
    }
}

/// Only the handler's scratch copy receives this hint. The canonical
/// request, original hook input, journal and model never receive it. A
/// missing binding says nothing about the command's exit status.
async fn terminal_hint(
    event: &mut HookEvent,
    registry: Option<&dyn crate::contracts::ToolTerminalHost>,
) {
    use crate::model_standard::ContentPart;
    use serde_json::Value;
    const KEY: &str = "proteus/unbound_terminals_v1";
    let (meta, messages) = match event {
        HookEvent::BeforeModel { request, .. } => (&mut request.metadata, &request.messages),
        HookEvent::BeforeContext { input, output, .. } => {
            let Some(request) = &mut input.request else {
                return;
            };
            (&mut request.metadata, &output.messages)
        }
        _ => return,
    };
    if let Some(fields) = meta.as_object_mut() {
        fields.remove(KEY);
    } else if !meta.is_null() {
        return;
    }
    let Some(registry) = registry else { return };
    let Some(ids) = registry.registered_terminal_ids().await else {
        return;
    };
    // Intersect with the history already visible to this handler. Never
    // disclose unrelated terminals or probe a process to make a prompt.
    let mut unbound = Vec::new();
    for row in messages {
        row.parts.with_parts(|parts| {
            for part in parts {
                if let ContentPart::ToolResult { result } = &part.payload
                    && result.metadata["exited"] == false
                    && let Some(raw) = result.metadata["tool_terminal"]["id"].as_str()
                    && let Ok(id) = uuid::Uuid::parse_str(raw)
                    && id.get_version_num() == 4
                    && id.to_string() == raw
                    && !ids.contains(&id)
                {
                    unbound.push(Value::String(raw.into()));
                }
            }
        });
    }
    if !unbound.is_empty() {
        meta[KEY] = Value::Array(unbound);
    }
}

// This is a recording policy, applied only after normal hook validation.
// Only ordered originals, verified output excerpts and transient annotations
// qualify. Other edits to instructions, text, reasoning or tools retain the trace.
fn request_projection(event: &HookEvent, response: &HookResponse) -> bool {
    use crate::model_standard::{ContentPart, MessageRole, ModelOperation};
    let (
        HookEvent::BeforeModel {
            origin: crate::contracts::ModelCallOrigin::Direct,
            request,
        },
        HookResponse::ModelContext {
            messages,
            instructions,
        },
    ) = (event, response)
    else {
        return false;
    };
    if request.operation != ModelOperation::Complete || request.instructions != *instructions {
        return false;
    }
    // A hook may annotate each completed group in addition to the three
    // free-standing notes (header, memory, alert). Check identities in two
    // linear passes, not one full scan for every step in a long session.
    let mut original = request.messages.iter();
    let mut additions = std::collections::HashSet::new();
    let mut standalone = 0;
    let mut after_result = false;
    for message in messages {
        if message.role == MessageRole::User
            && let [part] = message.parts.as_slice()
            && part.scope == crate::model_standard::PartScope::Request
            && part.provenance == crate::model_standard::PartProvenance::ContextBuilder
            && matches!(part.payload, ContentPart::Context { .. })
        {
            // Request context already injected by the workflow is an original
            // message, not a new annotation. Match it without skipping rows.
            if original.as_slice().first() == Some(message) {
                original.next();
            } else {
                standalone += usize::from(!after_result);
                if standalone > 3 || !additions.insert(message.id) {
                    return false;
                }
            }
        } else if !original.any(|m| m == message || excerpt::matches(m, message)) {
            return false;
        }
        after_result = message.role == MessageRole::Tool;
    }
    !request.messages.iter().any(|m| additions.contains(&m.id))
}

#[cfg(test)]
#[path = "execution_hooks_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "execution_hooks_selection_benchmark.rs"]
mod selection_benchmark;
