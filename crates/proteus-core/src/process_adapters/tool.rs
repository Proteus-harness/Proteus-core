use std::{collections::HashMap, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;

use crate::contracts::{
    PROCESS_TOOL_CONTRACT_VERSION, PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD,
    ProcessToolInvokeInput, ProcessToolInvokeResponse, ProcessToolListResponse, ProcessToolOwner,
    ProvidedTool, Tool, ToolContext, ToolSource,
};
use crate::domain::{ToolCall, ToolResult, ToolSpec};

use super::{ProcessExportClient, ProcessExportConfig};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

pub(crate) struct ProcessToolDiscovery {
    pub tools: HashMap<String, Vec<ProvidedTool>>,
    pub failures: Vec<anyhow::Error>,
}

pub(crate) fn build_process_tools(
    configs: &[ProcessExportConfig],
    workspace: &Path,
    skills: &crate::domain::SkillRuntimeSettings,
) -> Result<ProcessToolDiscovery> {
    let mut tools = HashMap::<String, Vec<ProvidedTool>>::new();
    let mut failures = Vec::new();
    for config in configs.iter().cloned() {
        let discovery = (|| -> Result<_> {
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
            Ok((client, response))
        })()
        .with_context(|| {
            format!(
                "tool discovery for {:?}/tool/{}",
                config.component_id(),
                config.module_id()
            )
        });
        let (client, response) = match discovery {
            Ok(discovery) => discovery,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        for definition in response.result {
            let spec = definition.spec;
            let name = spec.name.clone();
            // The bootstrap/list deadline is not the invocation budget. Each
            // listed tool supplies its own execution timeout through ToolSpec;
            // an explicit host export override still wins. The
            // grace leaves settlement to the outer ToolRegistry timeout. Reuse
            // the already validated export and initialized broker.
            let timeout_ms = spec
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .saturating_add(1_000);
            let invocation_client = Arc::new(client.with_timeout(config.timeout(timeout_ms)));
            let tool: Arc<dyn Tool> = Arc::new(ProcessTool {
                spec,
                model_visible: definition.model_visible,
                user_command: definition.user_command,
                client: invocation_client,
                skills: skills.clone(),
            });
            let source = ToolSource::Process {
                owner: ProcessToolOwner {
                    component_id: config.component_id().to_owned(),
                    module_id: config.module_id().to_owned(),
                },
            };
            tools
                .entry(name)
                .or_default()
                .push(ProvidedTool::new(source, tool));
        }
    }
    Ok(ProcessToolDiscovery { tools, failures })
}

struct ProcessTool {
    spec: ToolSpec,
    model_visible: bool,
    user_command: Option<crate::contracts::ToolUserCommand>,
    client: Arc<ProcessExportClient>,
    skills: crate::domain::SkillRuntimeSettings,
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
        let request = ProcessToolInvokeInput {
            call: call.clone(),
            cwd: ctx.cwd,
            attribution: ctx.attribution,
            skills: self.skills.clone(),
        };
        let terminal_context = proteus_contracts::process_module::ToolModuleInvocationContext {
            cwd: request.cwd.clone(),
            attribution: request.attribution.clone(),
            skills: request.skills.clone(),
            config: serde_json::Value::Null,
        };
        let terminal_ref = Arc::new(tokio::sync::Mutex::new(None));
        let cancellation = ctx.cancellation;
        let response: ProcessToolInvokeResponse = self
            .client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_TOOL_INVOKE_METHOD,
                request,
                Arc::new(host::ToolHost {
                    terminal_host: ctx.terminal_host,
                    terminal_client: self.client.clone(),
                    terminal_context,
                    terminal_ref: terminal_ref.clone(),
                    operations: ctx.host,
                    conversation: ctx.conversation,
                    session_id: ctx.conversation_session_id,
                    call: call.clone(),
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
