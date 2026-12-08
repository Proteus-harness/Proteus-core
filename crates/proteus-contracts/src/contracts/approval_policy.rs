use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

use std::path::Path;

use crate::domain::{PolicyDecision, ToolCall, ToolSpec};

/// Permission grants owned by one execution capability binding.
///
/// Конвенция approval-gated grants: если tool-вызов прошёл через явный user
/// approval (`PolicyDecision::Ask` → approved) и его успешный результат
/// содержит `metadata.granted_permissions` (массив строк), ядро мержит эти
/// строки в grant store текущего execution binding. Policy видит их в
/// `PolicyContext::granted_permissions` и может пропускать последующие вызовы
/// без повторного Ask (например, `escalated_exec` для unsandboxed shell).
///
/// Root Turn получает новый execution context и новый grant store. Более узкий
/// child binding внутри того же logical execution также может получить пустой
/// store, чтобы authority не расширялась автоматически. Ядро учитывает
/// `granted_permissions` только на approved-пути, поэтому tools, выдающие
/// гранты (`request_permissions`), должны стоять в `ask_before` конфигурации
/// policy — иначе grant не запишется.
#[derive(Debug, Default)]
pub struct ExecutionPermissionGrants {
    granted: Mutex<BTreeSet<String>>,
}

impl ExecutionPermissionGrants {
    pub fn grant(&self, permissions: impl IntoIterator<Item = String>) {
        self.lock().extend(permissions);
    }

    /// Отсортированный снимок для передачи в `PolicyContext`/DTO.
    pub fn snapshot(&self) -> Vec<String> {
        self.lock().iter().cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.granted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PolicyContext {
    pub cwd: PathBuf,
    pub tool_spec: Option<ToolSpec>,
    /// Execution-bound гранты, выданные через approval-gated tool results
    /// (см. [`ExecutionPermissionGrants`]).
    pub granted_permissions: Vec<String>,
}

impl PolicyContext {
    pub fn new(cwd: PathBuf, tool_spec: Option<ToolSpec>) -> Self {
        Self {
            cwd,
            tool_spec,
            granted_permissions: Vec::new(),
        }
    }

    pub fn with_granted_permissions(mut self, granted_permissions: Vec<String>) -> Self {
        self.granted_permissions = granted_permissions;
        self
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PolicyVisibilityContext {
    pub cwd: PathBuf,
    pub tool_spec: ToolSpec,
}

impl PolicyVisibilityContext {
    pub fn new(cwd: PathBuf, tool_spec: ToolSpec) -> Self {
        Self { cwd, tool_spec }
    }
}

#[async_trait::async_trait]
pub trait ApprovalPolicy: Send + Sync {
    fn evaluate(&self, call: &ToolCall, ctx: &PolicyContext) -> PolicyDecision;

    fn evaluate_visibility(&self, ctx: &PolicyVisibilityContext) -> PolicyDecision;

    async fn evaluate_call(
        &self,
        call: &ToolCall,
        ctx: &PolicyContext,
    ) -> anyhow::Result<PolicyDecision> {
        Ok(self.evaluate(call, ctx))
    }

    async fn evaluate_visible_tools(
        &self,
        cwd: &Path,
        tools: &[ToolSpec],
    ) -> anyhow::Result<Vec<PolicyDecision>> {
        Ok(tools
            .iter()
            .map(|tool| {
                self.evaluate_visibility(&PolicyVisibilityContext::new(
                    cwd.to_path_buf(),
                    tool.clone(),
                ))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_deduplicate_and_snapshot_sorted() {
        let grants = ExecutionPermissionGrants::default();
        grants.grant(["escalated_exec".to_owned(), "b".to_owned()]);
        grants.grant(["escalated_exec".to_owned(), "a".to_owned()]);

        assert_eq!(grants.snapshot(), vec!["a", "b", "escalated_exec"]);
    }
}
