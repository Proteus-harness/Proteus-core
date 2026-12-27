use std::{borrow::Cow, collections::HashMap, path::PathBuf, sync::Arc};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
pub use proteus_kernel::CancellationToken;

use crate::{
    contracts::{AgentControlToolHost, ExecutionAttribution, UserInputTransport},
    domain::{AgentTask, ToolCall, ToolResult, ToolSpec},
};

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub attribution: ExecutionAttribution,
    pub cancellation: CancellationToken,
    pub user_input: Option<Arc<dyn UserInputTransport>>,
    /// Текущий canonical task. Обычным tools достаточно `cwd`; facade-tools,
    /// создающие дочернюю работу, сохраняют исходный task как parent context.
    pub task: Option<AgentTask>,
    /// Runtime-bound capability для facade-tool `task`. Dylib tools её не
    /// получают через свой ABI и не могут вызывать subagent slot напрямую.
    pub agent_control: Option<Arc<dyn AgentControlToolHost>>,
    /// Read-only canonical history; absent for detached/non-conversation work.
    pub conversation: Option<Arc<dyn super::ConversationReader>>,
    pub host: Option<Arc<dyn super::ToolHost>>,
    pub terminal_host: Option<Arc<dyn super::ToolTerminalHost>>,
    pub conversation_session_id: Option<crate::domain::SessionId>,
}

impl ToolContext {
    pub fn new(cwd: PathBuf, attribution: ExecutionAttribution) -> Self {
        Self {
            cwd,
            attribution,
            cancellation: CancellationToken::new(),
            user_input: None,
            task: None,
            agent_control: None,
            conversation: None,
            host: None,
            terminal_host: None,
            conversation_session_id: None,
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// Read-only inventory views can borrow an immutable specification.
    /// Dynamic tools continue to take a fresh owned sample through spec().
    fn display_spec(&self) -> Cow<'_, ToolSpec> {
        Cow::Owned(self.spec())
    }

    fn model_visible(&self) -> bool {
        true
    }
    fn user_command(&self) -> Option<super::ToolUserCommand> {
        None
    }
    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult>;
}

pub use super::tool_source::{ProcessToolOwner, ToolSource};

#[derive(Clone)]
pub struct ToolEntry {
    pub source: ToolSource,
    pub tool: Arc<dyn Tool>,
}

#[derive(Clone)]
struct RegisteredTool {
    entry: ToolEntry,
    schema_cache: Arc<crate::domain::tool_validation::ToolSchemaCache>,
}

#[derive(Clone, Default)]
pub struct ToolRegistry {
    // Execution bindings and nested tool hosts clone the registry per call.
    // One shared catalog owns both the tool and its bounded schema cache.
    // Tool::spec() stays live; registration detaches only the updated catalog.
    tools: Arc<HashMap<String, RegisteredTool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T>(&mut self, tool: T) -> Result<()>
    where
        T: Tool + 'static,
    {
        self.register_with_source(ToolSource::builtin("core"), tool)
    }

    pub fn register_with_source<T>(&mut self, source: ToolSource, tool: T) -> Result<()>
    where
        T: Tool + 'static,
    {
        self.register_arc(source, Arc::new(tool))
    }

    pub fn register_arc(&mut self, source: ToolSource, tool: Arc<dyn Tool>) -> Result<()> {
        self.register_arc_with_cache(source, tool, Arc::default())
    }

    /// Re-register the same tool identity while sharing its bounded schema cache.
    /// All registration checks, including a fresh Tool::spec(), still apply.
    pub fn register_from(&mut self, registry: &Self, name: &str) -> Result<()> {
        let entry = registry
            .tools
            .get(name)
            .ok_or_else(|| anyhow!("unknown tool: {name}"))?;
        self.register_arc_with_cache(
            entry.entry.source.clone(),
            Arc::clone(&entry.entry.tool),
            Arc::clone(&entry.schema_cache),
        )
    }

    fn register_arc_with_cache(
        &mut self,
        source: ToolSource,
        tool: Arc<dyn Tool>,
        cache: Arc<crate::domain::tool_validation::ToolSchemaCache>,
    ) -> Result<()> {
        let spec = tool.spec();
        anyhow::ensure!(
            !matches!(
                spec.surface,
                crate::domain::ToolSurface::WorkflowFunction { .. }
            ),
            "workflow-owned tool '{}' cannot register as a host tool",
            spec.name
        );
        if let Some(existing) = self.tools.get(&spec.name) {
            return Err(anyhow!(
                "duplicate tool registration: {} from {} conflicts with {}",
                spec.name,
                source.label(),
                existing.entry.source.label()
            ));
        }
        cache.validator(&spec).map_err(anyhow::Error::msg)?;
        if let Some(command) = tool.user_command() {
            super::validate_command_name(&command.name)?;
            anyhow::ensure!(
                !self.tools.values().any(|registered| registered
                    .entry
                    .tool
                    .user_command()
                    .is_some_and(|other| other.name == command.name)),
                "duplicate user command: /{}",
                command.name
            );
            if let Some(error) = cache.validate_call_args(
                &ToolCall::new(
                    "command-validation",
                    &spec.name,
                    serde_json::json!({"arguments":""}),
                ),
                &spec,
            ) {
                return Err(anyhow!("invalid command tool: {error}"));
            }
        }
        Arc::make_mut(&mut self.tools).insert(
            spec.name,
            RegisteredTool {
                entry: ToolEntry { source, tool },
                schema_cache: cache,
            },
        );
        Ok(())
    }

    /// Discard compiled schemas owned solely by this idle registry. Live clones
    /// share the catalog, while a model selection may share individual entries.
    /// Registration and the next validation still check the current tool spec.
    pub fn release_idle_validators(&self) -> usize {
        if Arc::strong_count(&self.tools) != 1 {
            return 0;
        }
        self.tools
            .values()
            .filter(|tool| {
                Arc::strong_count(&tool.schema_cache) == 1 && tool.schema_cache.release_if_idle()
            })
            .count()
    }

    /// Validate fresh arguments against the caller's current captured spec.
    /// Cached schema compilation is not visibility or execution authority.
    pub fn validate_call_args(&self, call: &ToolCall, spec: &ToolSpec) -> Option<String> {
        match self.tools.get(&call.name) {
            Some(registered) => registered.schema_cache.validate_call_args(call, spec),
            None => crate::domain::validate_tool_call_args(call, spec),
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .get(name)
            .map(|registered| Arc::clone(&registered.entry.tool))
    }

    /// Visit advertised commands without collecting them. The iteration order is unspecified.
    pub fn iter_user_commands(&self) -> impl Iterator<Item = (super::ToolUserCommand, String)> {
        self.iter().filter_map(|entry| {
            entry
                .tool
                .user_command()
                .map(|command| (command, entry.tool.spec().name))
        })
    }

    pub fn user_commands(&self) -> Vec<(super::ToolUserCommand, String)> {
        let mut commands = self.iter_user_commands().collect::<Vec<_>>();
        commands.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        commands
    }

    pub fn entry(&self, name: &str) -> Option<ToolEntry> {
        self.tools
            .get(name)
            .map(|registered| registered.entry.clone())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut entries = self
            .tools
            .values()
            .map(|registered| (registered.entry.tool.spec(), &registered.entry.source))
            .collect::<Vec<_>>();
        entries.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name));
        // Registration names are unique, but a current Tool::spec() may have
        // changed its name. Preserve the source-label tie order in that case,
        // formatting each colliding entry's label only once, not per comparison.
        for group in entries.chunk_by_mut(|(left, _), (right, _)| left.name == right.name) {
            if group.len() > 1 {
                group.sort_by_cached_key(|(_, source)| source.label());
            }
        }
        entries.into_iter().map(|(spec, _source)| spec).collect()
    }

    /// Visit registered tools without cloning their metadata or imposing an order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &ToolEntry> {
        self.tools.values().map(|registered| &registered.entry)
    }

    pub fn entries(&self) -> Vec<(ToolSource, ToolSpec)> {
        let mut entries = self
            .iter()
            .map(|entry| (entry.source.clone(), entry.tool.spec()))
            .collect::<Vec<_>>();
        entries.sort_by(|(left_source, left), (right_source, right)| {
            left.name
                .cmp(&right.name)
                .then_with(|| left_source.label().cmp(&right_source.label()))
        });
        entries
    }

    pub fn spec(&self, name: &str) -> Result<ToolSpec> {
        self.get(name)
            .map(|tool| tool.spec())
            .ok_or_else(|| anyhow!("unknown tool: {name}"))
    }
}

#[cfg(test)]
#[path = "tool/schema_cache_tests.rs"]
mod schema_cache_tests;
