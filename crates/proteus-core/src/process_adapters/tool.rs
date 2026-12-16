use std::{path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;

use crate::contracts::{
    PROCESS_TOOL_CONTRACT_VERSION, PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD,
    ProcessToolDefinition, ProcessToolInvokeInput, ProcessToolInvokeResponse,
    ProcessToolListResponse, ProcessToolOwner, ProvidedTool, Tool, ToolContext, ToolSource,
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

#[async_trait]
impl Tool for ProcessTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn model_visible(&self) -> bool {
        self.model_visible
    }
    fn user_command(&self) -> Option<crate::contracts::ToolUserCommand> {
        self.user_command.clone()
    }

    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult> {
        // The process request never includes the parent task. Release its
        // private copy before cloning the tool call.
        drop(ctx.task);
        // The wire request and host callbacks must describe the same invocation.
        let input = Arc::new(ProcessToolInvokeInput {
            call: call.clone(),
            cwd: ctx.cwd,
            attribution: ctx.attribution,
            skills: self.skills.as_ref().clone(),
        });
        let terminal_ref = Arc::new(tokio::sync::Mutex::new(None));
        let cancellation = ctx.cancellation;
        let response: ProcessToolInvokeResponse = self
            .client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_TOOL_INVOKE_METHOD,
                input.as_ref(),
                Arc::new(host::ToolHost {
                    terminal_host: ctx.terminal_host,
                    terminal_client: self.client.clone(),
                    input: input.clone(),
                    terminal_ref: terminal_ref.clone(),
                    operations: ctx.host,
                    conversation: ctx.conversation,
                    session_id: ctx.conversation_session_id,
                    cancellation: cancellation.clone(),
                }),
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

mod host;
