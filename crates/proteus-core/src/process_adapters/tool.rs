use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;

use crate::contracts::{
    PROCESS_TOOL_CONTRACT_VERSION, PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD,
    ProcessToolDefinition, ProcessToolInvokeResponse, ProcessToolListResponse, ProcessToolOwner,
    ProvidedTool, Tool, ToolContext, ToolSource,
};
use crate::domain::{ToolCall, ToolResult, ToolSpec};

use super::{ProcessExportClient, ProcessExportConfig};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// A list response is not an execution binding. Only selected offers
/// receive an invocation client and the shared profile skill settings.
pub(crate) struct ProcessToolPack<'a> {
    pub(crate) source: ToolSource,
    config: &'a ProcessExportConfig,
    client: ProcessExportClient,
}

impl<'a> ProcessToolPack<'a> {
    pub(crate) fn discover(
        config: &'a ProcessExportConfig,
        workspace: &Path,
    ) -> Result<(Self, Vec<ProcessToolDefinition>)> {
        let (client, definitions) = (|| -> Result<_> {
            let client = ProcessExportClient::connect(
                "tool",
                PROCESS_TOOL_CONTRACT_VERSION,
                config.clone(),
                workspace,
                DEFAULT_TIMEOUT_MS,
            )?;
            let response: ProcessToolListResponse =
                client.invoke_bootstrap(PROCESS_TOOL_LIST_METHOD, &())?;
            ensure!(
                !response.result.is_empty(),
                "process Tool module {:?} returned no tool specs",
                client.module_id()
            );
            Ok((client, response.result))
        })()
        .with_context(|| {
            format!(
                "tool discovery for {:?}/tool/{}",
                config.component_id(),
                config.module_id()
            )
        })?;
        let source = ToolSource::Process {
            owner: ProcessToolOwner {
                component_id: config.component_id().to_owned(),
                module_id: config.module_id().to_owned(),
            },
        };
        Ok((
            Self {
                source,
                config,
                client,
            },
            definitions,
        ))
    }

    pub(crate) fn bind(
        &self,
        definition: ProcessToolDefinition,
        skills: Arc<crate::domain::SkillRuntimeSettings>,
    ) -> ProvidedTool {
        // The bootstrap/list deadline is not the invocation budget. The
        // export override still wins; the grace leaves settlement to the registry.
        let timeout_ms = definition
            .spec
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .saturating_add(1_000);
        ProvidedTool::new(
            self.source.clone(),
            Arc::new(ProcessTool {
                spec: definition.spec,
                model_visible: definition.model_visible,
                user_command: definition.user_command,
                client: Arc::new(self.client.with_timeout(self.config.timeout(timeout_ms))),
                skills,
            }),
        )
    }
}

struct ProcessTool {
    spec: ToolSpec,
    model_visible: bool,
    user_command: Option<crate::contracts::ToolUserCommand>,
    client: Arc<ProcessExportClient>,
    skills: Arc<crate::domain::SkillRuntimeSettings>,
}

// The worker still decodes the exact ProcessToolInvokeInput wire fields.
// Only callbacks need an independently owned context, not the full call.
#[derive(serde::Serialize)]
struct InvokeInput<'a> {
    call: &'a ToolCall,
    cwd: PathBuf,
    attribution: crate::contracts::ExecutionAttribution,
    skills: &'a crate::domain::SkillRuntimeSettings,
}

#[async_trait]
impl Tool for ProcessTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn display_spec(&self) -> std::borrow::Cow<'_, ToolSpec> {
        std::borrow::Cow::Borrowed(&self.spec)
    }
    fn model_visible(&self) -> bool {
        self.model_visible
    }
    fn user_command(&self) -> Option<crate::contracts::ToolUserCommand> {
        self.user_command.clone()
    }

    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult> {
        // The process request never includes the parent task. Release its
        // private copy before preparing the wire request.
        drop(ctx.task);
        let input = InvokeInput {
            call,
            cwd: ctx.cwd,
            attribution: ctx.attribution,
            skills: self.skills.as_ref(),
        };
        let terminal_ref = Arc::new(tokio::sync::Mutex::new(None));
        let cancellation = ctx.cancellation;
        let response: ProcessToolInvokeResponse = self
            .client
            .invoke_with_dispatcher_factory(
                PROCESS_TOOL_INVOKE_METHOD,
                input,
                |params| serde_json::to_value(params),
                |input| {
                    Arc::new(host::ToolHost {
                        terminal_host: ctx.terminal_host,
                        terminal_client: self.client.clone(),
                        input: Arc::new(host::InvocationContext {
                            call_id: input.call.id.clone(),
                            context:
                                proteus_contracts::process_module::ToolModuleInvocationContext {
                                    cwd: input.cwd,
                                    attribution: input.attribution,
                                    skills: input.skills.clone(),
                                    config: serde_json::Value::Null,
                                },
                        }),
                        terminal_ref: terminal_ref.clone(),
                        operations: ctx.host,
                        conversation: ctx.conversation,
                        session_id: ctx.conversation_session_id,
                        cancellation: cancellation.clone(),
                    })
                },
                &cancellation,
            )
            .await?;
        let mut result = response.result;
        if let Some(terminal) = terminal_ref.lock().await.take() {
            if !result.metadata.is_object() {
                result.metadata = serde_json::json!({});
            }
            result.metadata["tool_terminal"] = serde_json::to_value(terminal)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
#[test]
fn borrowed_tool_invocation_has_the_exact_worker_wire_shape() {
    let call = ToolCall::new("probe", "test", serde_json::json!({"text": "sample"}))
        .with_raw_arguments("{\"text\":\"sample\"}");
    let cwd = PathBuf::from("fixture");
    let attribution =
        crate::contracts::ExecutionAttribution::detached(crate::domain::new_execution_id());
    let skills = crate::domain::SkillRuntimeSettings::default();
    let owned = crate::contracts::ProcessToolInvokeInput {
        call: call.clone(),
        cwd: cwd.clone(),
        attribution,
        skills: skills.clone(),
    };
    let borrowed = InvokeInput {
        call: &call,
        cwd,
        attribution,
        skills: &skills,
    };
    assert_eq!(
        serde_json::to_vec(&owned).unwrap(),
        serde_json::to_vec(&borrowed).unwrap(),
    );
}

mod host;
