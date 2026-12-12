use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::domain::{AgentTask, ToolSafety, ToolSpec};

#[cfg(test)]
#[path = "tool_selection_lookup_tests.rs"]
mod lookup_tests;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolSelectionRequest {
    pub task: AgentTask,
    pub cwd: PathBuf,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub max_tools: Option<usize>,
    #[serde(default)]
    pub reason: Option<String>,
    /// Фаза workflow ("plan"/"execute"/"review"/...), если workflow фазовый.
    /// Selector может использовать её для phase-aware отбора tools.
    #[serde(default)]
    pub phase: Option<String>,
}

impl ToolSelectionRequest {
    pub fn new(task: AgentTask) -> Self {
        Self {
            cwd: task.cwd.clone(),
            task,
            query: None,
            max_tools: None,
            reason: None,
            phase: None,
        }
    }

    pub fn with_query(mut self, query: impl Into<String>) -> Self {
        self.query = Some(query.into());
        self
    }

    pub fn with_max_tools(mut self, max_tools: usize) -> Self {
        self.max_tools = Some(max_tools);
        self
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn with_phase(mut self, phase: impl Into<String>) -> Self {
        self.phase = Some(phase.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolSelectionInput {
    pub request: ToolSelectionRequest,
    pub candidates: Vec<ToolSpec>,
}

impl ToolSelectionInput {
    pub fn new(request: ToolSelectionRequest, candidates: Vec<ToolSpec>) -> Self {
        Self {
            request,
            candidates,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolSelectionOutput {
    pub tools: Vec<ToolSpec>,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

impl ToolSelectionOutput {
    pub fn new(tools: Vec<ToolSpec>) -> Self {
        Self {
            tools,
            metadata: serde_json::Value::Null,
        }
    }

    /// Selection can reorder or omit candidates, but cannot redefine tools.
    pub fn validate_against(&self, candidates: &[ToolSpec]) -> Result<()> {
        // Index repeated lookups without copying specs. Tiny selections keep
        // their direct scan: building the whole catalog index costs more there.
        if self.tools.len() < 64 || candidates.len() < 64 {
            return self.validate_against_linear(candidates);
        }
        let mut candidates_by_name = std::collections::HashMap::with_capacity(candidates.len());
        for candidate in candidates {
            // None marks an ambiguous name. The public contract accepts any
            // equal candidate, so neither first-wins nor last-wins is valid.
            candidates_by_name
                .entry(&candidate.name)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(candidate));
        }
        // Consume each catalog name once. Only on a miss must we distinguish
        // a previously selected name from a name absent from the catalog.
        for (index, tool) in self.tools.iter().enumerate() {
            let matches = match candidates_by_name.remove(&tool.name) {
                Some(Some(candidate)) => candidate == tool,
                Some(None) => candidates.iter().any(|candidate| candidate == tool),
                None => {
                    ensure!(
                        !self.tools[..index]
                            .iter()
                            .any(|prior| prior.name == tool.name),
                        "duplicate selected tool: {}",
                        tool.name
                    );
                    false
                }
            };
            ensure!(
                matches,
                "tool selection changed or invented registered tool '{}'",
                tool.name
            );
        }
        Ok(())
    }

    // Keep the established scan separate from the larger indexed path. The
    // release probe covers small selections in both small and large catalogs.
    #[inline(never)]
    fn validate_against_linear(&self, candidates: &[ToolSpec]) -> Result<()> {
        // No valid prefix can contain more distinct names than the catalog.
        let mut names =
            std::collections::HashSet::with_capacity(self.tools.len().min(candidates.len()));
        for tool in &self.tools {
            ensure!(
                names.insert(&tool.name),
                "duplicate selected tool: {}",
                tool.name
            );
            ensure!(
                candidates.iter().any(|candidate| candidate == tool),
                "tool selection changed or invented registered tool '{}'",
                tool.name
            );
        }
        Ok(())
    }
}

/// Compact, host-owned identity from the policy-visible selection snapshot.
/// It carries no schema and does not grant permission to invoke a tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolSelectionCandidate {
    pub name: String,
    pub safety: ToolSafety,
}

impl ToolSelectionCandidate {
    pub fn new(name: impl Into<String>, safety: ToolSafety) -> Self {
        Self {
            name: name.into(),
            safety,
        }
    }
}

/// One selection operation: validated hook output and the same visible catalog.
/// The host builds `candidates`; a selection hook cannot supply or amend it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolSelectionSnapshot {
    pub output: ToolSelectionOutput,
    pub candidates: Vec<ToolSelectionCandidate>,
}

impl ToolSelectionSnapshot {
    pub fn new(output: ToolSelectionOutput, candidates: Vec<ToolSelectionCandidate>) -> Self {
        Self { output, candidates }
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selection_snapshot_is_strict_and_keeps_hook_output_separate() {
        let mut output = ToolSelectionOutput::new(vec![]);
        output.metadata = json!({"candidates":"opaque hook metadata"});
        let snapshot = ToolSelectionSnapshot::new(
            output,
            vec![ToolSelectionCandidate::new("read", ToolSafety::ReadOnly)],
        );
        let wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            wire,
            json!({
                "output":{"tools":[],"metadata":{"candidates":"opaque hook metadata"}},
                "candidates":[{"name":"read","safety":"ReadOnly"}]
            })
        );
        assert_eq!(
            serde_json::from_value::<ToolSelectionSnapshot>(wire.clone()).unwrap(),
            snapshot
        );
        for invalid in [
            json!({"tools":[],"metadata":null}),
            json!({"output":{"tools":[],"metadata":null}}),
            json!({"output":{"tools":[],"metadata":null},"candidates":[],"extra":true}),
            json!({"output":{"tools":[],"metadata":null},"candidates":[{"name":"read","safety":"ReadOnly","input_schema":{}}]}),
        ] {
            assert!(serde_json::from_value::<ToolSelectionSnapshot>(invalid).is_err());
        }
    }
}
