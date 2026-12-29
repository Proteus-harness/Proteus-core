use super::{ProcessExportClient, ProcessExportConfig, history_runs};
use crate::contracts::{
    HOOK_SHARED_CONTEXT_MESSAGES_FEATURE, HookEvent, HookHandler, HookHost, HookInput,
    HookResponse, PROCESS_HOOK_CONTRACT_VERSION, PROCESS_HOOK_INVOKE_METHOD, ProcessHookResponse,
};
use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;

use std::{path::Path, sync::Arc};

pub struct ProcessHookAdapter {
    client: ProcessExportClient,
    // No bodies or cross-execution addressable handles. The immutable
    // IndexedHistory checks the full ordered sequence before each invoke.
    primed: std::sync::Mutex<Option<crate::contracts::ExecutionAttribution>>,
}
impl ProcessHookAdapter {
    pub fn new(
        config: ProcessExportConfig,
        workspace: &Path,
        workflow_timeout_ms: u64,
    ) -> Result<Self> {
        let timeout_ms = if workflow_timeout_ms == 0 {
            30_000
        } else {
            workflow_timeout_ms.saturating_add(1_000)
        };
        Ok(Self {
            primed: Default::default(),
            client: ProcessExportClient::connect(
                "hook",
                PROCESS_HOOK_CONTRACT_VERSION,
                config,
                workspace,
                timeout_ms,
            )?,
        })
    }

    async fn invoke_history_selection(
        &self,
        request: impl Serialize + Send,
        cancellation: &crate::contracts::CancellationToken,
    ) -> Result<Option<crate::contracts::HistorySelection>> {
        self.client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_HOOK_INVOKE_METHOD,
                request,
                Arc::new(proteus_module_protocol::v1::NoAsyncHostRequests),
                cancellation,
            )
            .await
    }
}
#[async_trait]
impl HookHandler for ProcessHookAdapter {
    async fn prime_history(
        &self,
        page: crate::contracts::HistoryIndexPage,
        cancellation: &crate::contracts::CancellationToken,
    ) -> Result<bool> {
        self.client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_HOOK_INVOKE_METHOD,
                crate::contracts::HistoryIndexRequest {
                    prime_history: page,
                },
                Arc::new(proteus_module_protocol::v1::NoAsyncHostRequests),
                cancellation,
            )
            .await
    }

    fn indexes_history(&self) -> bool {
        self.client
            .supports_feature(crate::contracts::HOOK_INDEXED_HISTORY_FEATURE)
    }

    async fn select_history(
        &self,
        query: crate::contracts::HistorySelectionQuery,
        cancellation: &crate::contracts::CancellationToken,
    ) -> Result<Option<crate::contracts::HistorySelection>> {
        self.invoke_history_selection(
            crate::contracts::HistorySelectionRequest {
                select_history: query,
            },
            cancellation,
        )
        .await
    }

    async fn select_history_borrowed(
        &self,
        query: &crate::contracts::HistorySelectionQuery,
        cancellation: &crate::contracts::CancellationToken,
    ) -> Result<Option<crate::contracts::HistorySelection>> {
        self.invoke_history_selection(
            BorrowedHistorySelection {
                select_history: query,
            },
            cancellation,
        )
        .await
    }

    fn projects_model_context(&self) -> bool {
        self.client
            .supports_feature(crate::contracts::HOOK_REQUEST_PROJECTION_FEATURE)
    }

    fn needs_conversation(&self) -> bool {
        !self
            .client
            .supports_feature(crate::contracts::HOOK_NO_CONVERSATION_FEATURE)
    }

    async fn invoke(&self, mut input: HookInput, host: Arc<dyn HookHost>) -> Result<HookResponse> {
        let reuse_input_messages = match &mut input.event {
            HookEvent::BeforeContext { input, output, .. }
                if !host.is_cancelled()
                    && !output.changed
                    && !output.messages.is_empty()
                    && output.messages == input.messages
                    && self
                        .client
                        .supports_feature(HOOK_SHARED_CONTEXT_MESSAGES_FEATURE) =>
            {
                output.messages = Vec::new();
                Some(true)
            }
            _ => None,
        };
        let key = input.attribution;
        let mut priming = false;
        if self
            .client
            .supports_feature(proteus_contracts::standard_process_authority::HISTORY_RUNS)
        {
            let rows = match &mut input.event {
                HookEvent::BeforeContext { input, .. } if reuse_input_messages.is_some() => {
                    Some(&mut input.messages)
                }
                HookEvent::BeforeModel { request, .. } => Some(&mut request.messages),
                _ => None,
            };
            if let Some(rows) = rows
                && let Some(admitted) = history_runs::admit(rows)
            {
                if *self.primed.lock().unwrap() == Some(key) {
                    if let Some(packed) = history_runs::pack_admitted(admitted) {
                        *rows = packed;
                    }
                } else {
                    priming = true;
                }
            }
        }
        let opening = if priming
            && reuse_input_messages.is_some()
            && self
                .client
                .supports_feature(crate::contracts::HOOK_INDEXED_HISTORY_FEATURE)
        {
            use proteus_contracts::standard_process_authority::{
                HOOK_COMPACT_REFS, HOOK_REF_PAGES,
            };
            if self.client.supports_feature(HOOK_REF_PAGES) {
                Opening::Pages
            } else if self.client.supports_feature(HOOK_COMPACT_REFS) {
                Opening::Compact
            } else {
                Opening::Plain
            }
        } else {
            Opening::Plain
        };
        let response: ProcessHookResponse = self
            .client
            .invoke_with_dispatcher_and_cancel_check(
                PROCESS_HOOK_INVOKE_METHOD,
                HookInvocation {
                    input,
                    reuse_input_messages,
                    opening,
                },
                HookInvocation::encode,
                Arc::new(super::operation_host::OperationHost::Hook(host.clone())),
                move || host.is_cancelled(),
            )
            .await
            .map_err(decode_hook_failure)?;
        if matches!(response.result, HookResponse::RequireHistory) {
            *self.primed.lock().unwrap() = None;
        } else if priming {
            *self.primed.lock().unwrap() = Some(key);
        }
        Ok(response.result)
    }
}

#[derive(Serialize)]
struct BorrowedHistorySelection<'a> {
    select_history: &'a crate::contracts::HistorySelectionQuery,
}

#[cfg(test)]
mod selection_wire_tests {
    use super::*;

    #[test]
    fn compact_opening_only_changes_reference_rows_and_opt_in_flag() {
        use crate::{
            contracts::{
                ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution,
                HISTORY_REF_KEY,
            },
            domain::new_execution_id,
            model_standard::{CanonicalMessage as Row, MessagePhase, MessageRole},
        };
        use serde_json::json;
        let mut rows = vec![Row::text(MessageRole::User, "видимая строка 🧭")];
        for i in 0..32 {
            let mut row = Row::new(MessageRole::Tool, vec![])
                .with_name("чтение")
                .with_tool_call_id(format!("tool_{i}"));
            row.metadata = json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
            rows.push(row);
        }
        let mut tail =
            Row::new(MessageRole::Assistant, vec![]).with_phase(MessagePhase::Commentary);
        tail.metadata = json!({(HISTORY_REF_KEY):"ab".repeat(32)}).into();
        rows.push(tail);
        assert!(history_runs::eligible(&rows));
        let mut request = HookInvocation {
            input: HookInput {
                event: HookEvent::BeforeContext {
                    input: ContextPreparationInput::new(rows, None),
                    output: ContextPreparationOutput::unchanged(vec![]),
                    model_capabilities: None,
                    target: None,
                },
                attribution: ExecutionAttribution::detached(new_execution_id()),
                cwd: "/fixture".into(),
                conversation: None,
            },
            reuse_input_messages: Some(true),
            opening: Opening::Plain,
        };
        let mut expected = json!(request.input);
        expected["reuse_input_messages"] = json!(true);
        assert_eq!(request.encode().unwrap(), expected);
        let mut paged = HookInvocation {
            input: request.input.clone(),
            reuse_input_messages: Some(true),
            opening: Opening::Pages,
        };
        let page = paged.encode().unwrap();
        assert_eq!(page["ref_pages"], 34);
        assert!(page.get("compact_refs").is_none());
        let rows = page["event"]["input"]["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], expected["event"]["input"]["messages"][0]);
        assert!(rows[1].is_string());
        request.opening = Opening::Compact;
        expected["compact_refs"] = json!(true);
        for row in &mut expected["event"]["input"]["messages"]
            .as_array_mut()
            .unwrap()[1..]
        {
            *row = json!([
                row["id"],
                row["role"],
                row["phase"],
                row["name"],
                row["tool_call_id"],
                row["metadata"][HISTORY_REF_KEY]
            ]);
        }
        assert_eq!(request.encode().unwrap(), expected);
    }

    #[test]
    fn borrowed_selection_keeps_the_owned_request_wire_format() {
        use crate::contracts::{
            ExecutionAttribution, HistoryRowIdentity, HistorySelectionQuery,
            HistorySelectionRequest,
        };
        use crate::domain::{MessageId, new_execution_id};

        let query = HistorySelectionQuery {
            cwd: "/workspace/пример".into(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            revision: 17,
            rows: vec![HistoryRowIdentity {
                id: MessageId::from_u128(2),
                sha256: "ab".repeat(32),
            }],
        };
        let borrowed = serde_json::to_vec(&BorrowedHistorySelection {
            select_history: &query,
        })
        .unwrap();
        let owned = serde_json::to_vec(&HistorySelectionRequest {
            select_history: query,
        })
        .unwrap();
        assert_eq!(borrowed, owned);
    }
}

enum Opening {
    Plain,
    Compact,
    Pages,
}

#[derive(Serialize)]
struct HookInvocation {
    #[serde(flatten)]
    input: HookInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    reuse_input_messages: Option<bool>,
    #[serde(skip)]
    opening: Opening,
}

impl HookInvocation {
    // Preserve one ordered array for multipart framing and the transport's
    // revision check. Only the first, uncompressed set of stubs is expensive;
    // later calls already use run_v1 markers.
    fn encode(&mut self) -> serde_json::Result<serde_json::Value> {
        if matches!(self.opening, Opening::Plain) {
            return serde_json::to_value(self);
        }
        let HookEvent::BeforeContext { input, .. } = &mut self.input.event else {
            unreachable!("only a shared BeforeContext can seed the hook")
        };
        let rows = std::mem::take(&mut input.messages);
        let mut params = serde_json::to_value(&*self)?;
        let encoded = match self.opening {
            Opening::Pages => {
                params["ref_pages"] = rows.len().into();
                super::ref_pages::encode_rows(&rows)?
            }
            Opening::Compact => {
                params["compact_refs"] = true.into();
                history_runs::opening(rows)?
            }
            Opening::Plain => unreachable!(),
        };
        params["event"]["input"]["messages"] = encoded;
        Ok(params)
    }
}

fn decode_hook_failure(mut error: anyhow::Error) -> anyhow::Error {
    let data =
        if let Some(rpc) = error.downcast_mut::<proteus_module_protocol::ProcessModuleRpcError>() {
            rpc.data.take()
        } else {
            error
                .downcast_mut::<super::ProcessInvocationError>()
                .and_then(super::ProcessInvocationError::take_module_data)
        };
    let Some(data) = data else {
        return error;
    };
    match serde_json::from_value::<crate::model_standard::ModelFailure>(data) {
        Ok(failure) => failure.into(),
        Err(invalid) => anyhow::anyhow!("invalid hook model failure: {invalid}"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        contracts::{
            ContextPreparationInput, ContextPreparationOutput, ConversationSnapshot,
            ExecutionAttribution,
        },
        domain::{ToolCall, ToolResult, new_execution_id},
        model_standard::{
            CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, MessageRole,
        },
        process_adapters::{ProcessComponentConfig, ProcessComponentLauncher},
    };
    use proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES;
    use proteus_module_protocol::{ProcessComponentBinding, ProcessExportBinding};
    use serde_json::json;

    struct NoCallbacks;

    #[async_trait]
    impl HookHost for NoCallbacks {
        async fn complete_model(&self, _: CanonicalModelRequest) -> Result<CanonicalModelResponse> {
            panic!("fixture does not request models");
        }

        async fn execute_tool(&self, _: ToolCall) -> Result<ToolResult> {
            panic!("fixture does not request tools");
        }
    }

    #[tokio::test]
    async fn unchanged_context_crosses_the_default_frame_budget_without_a_duplicate() {
        let workspace = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_hook.py");
        for (mode, bytes, changed, frame_bytes) in [
            ("shared_context", 3 * 1024 * 1024, false, 8 * 1024 * 1024),
            ("shared_context", 9 * 1024 * 1024, false, 32 * 1024 * 1024),
            ("shared_context", 64, true, 8 * 1024 * 1024),
            ("legacy_context", 64, false, 8 * 1024 * 1024),
        ] {
            let config: ProcessComponentConfig = serde_json::from_value(json!({
                "command": "python3",
                "args": [fixture, mode, "fixture", "hook-fixture"],
                "transport": {"max_frame_bytes": frame_bytes},
                "exports": {"hook": {"fixture": {}}}
            }))
            .unwrap();
            let binding = ProcessExportBinding::new(
                "hook",
                "fixture",
                PROCESS_HOOK_CONTRACT_VERSION,
                json!({}),
            )
            .unwrap();
            let component = ProcessComponentBinding::new(
                "hook-fixture",
                vec![binding],
                PROCESS_CONTRACT_AUTHORITIES,
            )
            .unwrap();
            let launcher = ProcessComponentLauncher::new(config, component).unwrap();
            let adapter = ProcessHookAdapter::new(
                launcher.export("hook", "fixture").unwrap(),
                workspace.path(),
                5_000,
            )
            .unwrap();
            let messages = vec![CanonicalMessage::text(MessageRole::User, "x".repeat(bytes))];
            let output = if changed {
                ContextPreparationOutput::changed(
                    vec![CanonicalMessage::text(
                        MessageRole::Assistant,
                        "transformed",
                    )],
                    None,
                )
            } else {
                ContextPreparationOutput::unchanged(messages.clone())
            };
            let input = HookInput {
                event: HookEvent::BeforeContext {
                    input: ContextPreparationInput::new(messages.clone(), None),
                    output,
                    model_capabilities: None,
                    target: None,
                },
                attribution: ExecutionAttribution::detached(new_execution_id()),
                cwd: workspace.path().into(),
                conversation: Some(ConversationSnapshot {
                    revision: 1,
                    messages,
                    model_context: vec![],
                }),
            };
            assert!(matches!(
                adapter.invoke(input, Arc::new(NoCallbacks)).await.unwrap(),
                HookResponse::Continue
            ));
        }
    }
}
