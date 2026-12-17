use super::AgentRuntime;
use crate::{
    contracts::{CancellationToken, ToolRegistry, ToolUserCommand},
    domain::{ToolCall, ToolResult, new_call_id},
};
use anyhow::{Result, anyhow};
use std::{borrow::Cow, sync::Arc};

impl AgentRuntime {
    pub async fn user_commands(&self) -> Vec<(ToolUserCommand, String)> {
        self.snapshot().await.registry.tools.user_commands()
    }

    /// Explicit user operation: no model/Turn required, normal tool safety applies.
    pub async fn execute_user_command(
        &self,
        name: &str,
        arguments: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolResult> {
        self.execute_user_command_with_args(name, Cow::Borrowed(arguments), cancellation)
            .await
    }

    pub(crate) async fn execute_user_command_with_args(
        &self,
        name: &str,
        arguments: Cow<'_, str>,
        cancellation: CancellationToken,
    ) -> Result<ToolResult> {
        let result = async {
            self.validate_cached_resume().await?;
            let admission = self.admit_execution(cancellation).await;
            let tool = command_tool(&admission.binding().runtime.registry.tools, name)
                .ok_or_else(|| anyhow!("unknown module command: /{name}"))?;
            let conversation = Arc::new(self.session.conversation_reader());
            self.bind_detached_tools(&admission)?
                .execute_enriched(
                    self.services.cwd.clone(),
                    ToolCall::new(
                        new_call_id(),
                        tool,
                        serde_json::Value::Object(
                            [(
                                "arguments".into(),
                                serde_json::Value::String(arguments.into_owned()),
                            )]
                            .into_iter()
                            .collect(),
                        ),
                    ),
                    |ctx| {
                        ctx.conversation = Some(conversation);
                        ctx.conversation_session_id = Some(self.session.session_id);
                    },
                )
                .await
        }
        .await;
        self.release_history_if_idle().await;
        result
    }
}

fn command_tool(tools: &ToolRegistry, name: &str) -> Option<String> {
    let mut selected = None;
    // Consume the full stream to preserve live user_command/spec calls, including after a match.
    for (command, tool) in tools.iter_user_commands() {
        if selected.is_none() && command.name == name {
            selected = Some(tool);
        }
    }
    selected
}
