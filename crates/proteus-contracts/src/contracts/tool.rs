use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use tokio::sync::Notify;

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

#[derive(Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationState>,
}

#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    notify: Notify,
    /// Дочерние токены (`child_token`): cancel родителя каскадится вниз,
    /// cancel ребёнка родителя не трогает. Weak — жизнью ребёнка владеет
    /// его собственный держатель, родитель только доставляет cancel.
    children: Mutex<Vec<Weak<CancellationState>>>,
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        cancel_state(&self.inner);
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        wait_for_cancellation(&self.inner, || {}).await;
    }

    /// Дочерний токен: отменяется вместе с родителем, но его собственный
    /// `cancel()` не влияет на родителя. Основа per-child cancellation
    /// (например, отмена одного субагента без отмены родительского turn-а).
    pub fn child_token(&self) -> Self {
        let child = Arc::new(CancellationState::default());
        {
            let mut children = self
                .inner
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            children.retain(|entry| entry.strong_count() > 0);
            children.push(Arc::downgrade(&child));
        }
        // Закрывает гонку: cancel родителя мог пройти до регистрации ребёнка
        // и не увидеть его в списке.
        if self.is_cancelled() {
            cancel_state(&child);
        }
        Self { inner: child }
    }
}

async fn wait_for_cancellation(state: &Arc<CancellationState>, waiter_registered: impl FnOnce()) {
    // `notify_waiters` does not leave a permit for a future waiter. Register
    // first, then inspect the durable flag, so cancellation in either order is
    // observed. The callback lets the unit test force that exact interleaving.
    let notified = state.notify.notified();
    waiter_registered();
    if state.cancelled.load(Ordering::SeqCst) {
        return;
    }
    notified.await;
}

fn cancel_state(state: &Arc<CancellationState>) {
    if state.cancelled.swap(true, Ordering::SeqCst) {
        return;
    }
    state.notify.notify_waiters();
    let children = {
        let mut children = state
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *children)
    };
    for child in children {
        if let Some(child) = child.upgrade() {
            cancel_state(&child);
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn model_visible(&self) -> bool {
        true
    }
    fn user_command(&self) -> Option<super::ToolUserCommand> {
        None
    }
    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_token_wakes_waiters() {
        let token = CancellationToken::new();
        let waiter = token.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            waiter.cancelled().await;
            tx.send(()).expect("send wake");
        });

        token.cancel();
        rx.await.expect("waiter should wake");
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_token_returns_immediately_after_cancel() {
        let token = CancellationToken::new();
        token.cancel();

        token.cancelled().await;

        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_between_waiter_registration_and_flag_check_is_observed() {
        let token = CancellationToken::new();
        let cancel = token.clone();

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_cancellation(&token.inner, move || cancel.cancel()),
        )
        .await
        .expect("cancellation after waiter registration must not be lost");

        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_wakes_all_registered_waiters() {
        let token = CancellationToken::new();
        let mut waiters = Vec::new();
        for _ in 0..8 {
            let waiter = token.clone();
            waiters.push(tokio::spawn(async move { waiter.cancelled().await }));
        }

        token.cancel();
        for waiter in waiters {
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("every registered waiter must wake")
                .expect("waiter task must complete");
        }
    }

    #[tokio::test]
    async fn parent_cancel_propagates_to_child_tokens() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        let grandchild = child.child_token();

        let waiter = grandchild.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            waiter.cancelled().await;
            tx.send(()).expect("send wake");
        });

        parent.cancel();
        rx.await.expect("grandchild waiter should wake");
        assert!(child.is_cancelled());
        assert!(grandchild.is_cancelled());
    }

    #[test]
    fn child_cancel_does_not_affect_parent() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        let sibling = parent.child_token();

        child.cancel();

        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(!sibling.is_cancelled());
    }

    #[test]
    fn child_token_of_cancelled_parent_is_already_cancelled() {
        let parent = CancellationToken::new();
        parent.cancel();

        let child = parent.child_token();

        assert!(child.is_cancelled());
    }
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

    pub fn user_commands(&self) -> Vec<(super::ToolUserCommand, String)> {
        let mut commands = self
            .tools
            .values()
            .filter_map(|registered| {
                let entry = &registered.entry;
                entry
                    .tool
                    .user_command()
                    .map(|command| (command, entry.tool.spec().name))
            })
            .collect::<Vec<_>>();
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
