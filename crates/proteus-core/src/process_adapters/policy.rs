use std::{path::Path, sync::Arc};

use crate::{
    contracts::{
        ApprovalPolicy, POLICY_VISIBILITY_BATCH_FEATURE, PROCESS_POLICY_CONTRACT_VERSION,
        PROCESS_POLICY_EVALUATE_METHOD, PROCESS_POLICY_VISIBILITY_METHOD, PolicyContext,
        PolicyVisibilityContext, ProcessPolicyEvaluateInput, ProcessPolicyResponse,
        ProcessPolicyVisibilityInput,
    },
    domain::{PolicyDecision, ToolCall, ToolSpec},
};
use anyhow::Result;

use super::{ProcessExportClient, ProcessExportConfig};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(serde::Serialize)]
struct BorrowedVisibilityBatch<'a> {
    cwd: &'a Path,
    tools: &'a [ToolSpec],
}

pub struct ProcessApprovalPolicy {
    client: Arc<ProcessExportClient>,
    batching: bool,
}

impl ProcessApprovalPolicy {
    pub fn new(config: ProcessExportConfig, workspace: &Path) -> Result<Self> {
        let client = Arc::new(ProcessExportClient::connect(
            "policy",
            PROCESS_POLICY_CONTRACT_VERSION,
            config,
            workspace,
            DEFAULT_TIMEOUT_MS,
        )?);
        let batching = client.supports_feature(POLICY_VISIBILITY_BATCH_FEATURE);
        Ok(Self { client, batching })
    }
}

#[async_trait::async_trait]
impl ApprovalPolicy for ProcessApprovalPolicy {
    async fn evaluate_call(&self, call: &ToolCall, ctx: &PolicyContext) -> Result<PolicyDecision> {
        let input = ProcessPolicyEvaluateInput {
            call: call.clone(),
            cwd: ctx.cwd.clone(),
            tool_spec: ctx.tool_spec.clone(),
            granted_permissions: ctx.granted_permissions.clone(),
        };
        let reply: ProcessPolicyResponse = self
            .client
            .invoke(PROCESS_POLICY_EVALUATE_METHOD, &input)
            .await?;
        Ok(reply.result)
    }

    async fn evaluate_visible_tools(
        &self,
        cwd: &Path,
        tools: &[ToolSpec],
    ) -> Result<Vec<PolicyDecision>> {
        use crate::contracts::{PROCESS_POLICY_VISIBILITY_BATCH_METHOD, ProcessModuleResponse};
        let client = self
            .client
            .with_timeout_cap(std::time::Duration::from_secs(5));
        if self.batching {
            let input = BorrowedVisibilityBatch { cwd, tools };
            let reply: ProcessModuleResponse<Vec<PolicyDecision>> = client
                .invoke(PROCESS_POLICY_VISIBILITY_BATCH_METHOD, &input)
                .await?;
            anyhow::ensure!(
                reply.result.len() == tools.len(),
                "invalid policy visibility batch result length"
            );
            return Ok(reply.result);
        }
        let mut decisions = Vec::with_capacity(tools.len());
        for tool in tools {
            let input = ProcessPolicyVisibilityInput {
                cwd: cwd.to_path_buf(),
                tool_spec: tool.clone(),
            };
            let reply: ProcessPolicyResponse = client
                .invoke(PROCESS_POLICY_VISIBILITY_METHOD, &input)
                .await?;
            decisions.push(reply.result);
        }
        Ok(decisions)
    }

    fn evaluate(&self, call: &ToolCall, ctx: &PolicyContext) -> PolicyDecision {
        let input = ProcessPolicyEvaluateInput {
            call: call.clone(),
            cwd: ctx.cwd.clone(),
            tool_spec: ctx.tool_spec.clone(),
            granted_permissions: ctx.granted_permissions.clone(),
        };
        match self
            .client
            .invoke_blocking::<_, ProcessPolicyResponse>(PROCESS_POLICY_EVALUATE_METHOD, &input)
        {
            Ok(response) => response.result,
            Err(error) => PolicyDecision::Deny {
                reason: format!("process policy failed: {error:#}"),
            },
        }
    }

    fn evaluate_visibility(&self, ctx: &PolicyVisibilityContext) -> PolicyDecision {
        let input = ProcessPolicyVisibilityInput {
            cwd: ctx.cwd.clone(),
            tool_spec: ctx.tool_spec.clone(),
        };
        match self
            .client
            .invoke_blocking::<_, ProcessPolicyResponse>(PROCESS_POLICY_VISIBILITY_METHOD, &input)
        {
            Ok(response) => response.result,
            Err(error) => PolicyDecision::Deny {
                reason: format!("process policy failed: {error:#}"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{contracts::ProcessPolicyVisibilityBatchInput, domain::ToolSafety};

    #[test]
    fn borrowed_visibility_catalogue_matches_the_contract() {
        let cwd = Path::new("рабочая/папка");
        let tools = [ToolSpec::new(
            "read_fixture",
            "Read fixture only",
            serde_json::json!({"type": "object", "properties": {"путь": {"type": "string"}}}),
            ToolSafety::ReadOnly,
        )];
        for tools in [&tools[..], &tools[..0]] {
            let legacy = ProcessPolicyVisibilityBatchInput {
                cwd: cwd.to_path_buf(),
                tools: tools.to_vec(),
            };
            let borrowed = BorrowedVisibilityBatch { cwd, tools };
            assert_eq!(
                serde_json::to_vec(&legacy).unwrap(),
                serde_json::to_vec(&borrowed).unwrap(),
            );
        }
    }
}
