use super::HistoryCompactionReport;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::domain::{
    AgentOutput, AgentTask, CallId, EventId, ImageRef, MessageId, ModelRef, SessionId, ThreadId,
    ToolCall, ToolResult, TurnId, new_event_id,
};
use crate::model_standard::{FinishReason, MessagePhase, TokenUsage};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct EventContext {
    pub session_id: SessionId,
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
}

impl EventContext {
    pub fn new(session_id: SessionId, thread_id: ThreadId, turn_id: Option<TurnId>) -> Self {
        Self {
            session_id,
            thread_id,
            turn_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct EventEnvelope {
    pub schema_version: u32,
    pub event_id: EventId,
    pub session_id: SessionId,
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
    pub seq: u64,
    pub timestamp_ms: i64,
    pub event: Event,
}

impl EventEnvelope {
    pub fn new(context: EventContext, seq: u64, event: Event) -> Self {
        Self {
            schema_version: 2,
            event_id: new_event_id(),
            session_id: context.session_id,
            thread_id: context.thread_id,
            turn_id: context.turn_id,
            seq,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            event,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TokenUsageSource {
    /// Local estimate only. Good for attribution, not billing truth.
    Estimated,
    /// Provider-reported totals only.
    Provider,
    /// Provider totals plus local category estimates.
    Mixed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SteeringDeliveryKind {
    /// Сообщение добавлено перед следующим model call после tool-батча
    /// текущего turn-а.
    Steering,
    /// В текущем turn-е подходящей tool-boundary не осталось, поэтому
    /// сообщение стало новым root turn после settlement предыдущего.
    FollowUp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TokenUsageCategory {
    pub name: String,
    pub tokens: u32,
    pub source: TokenUsageSource,
}

impl TokenUsageCategory {
    pub fn new(name: impl Into<String>, tokens: u32) -> Self {
        Self {
            name: name.into(),
            tokens,
            source: TokenUsageSource::Estimated,
        }
    }

    pub fn with_source(mut self, source: TokenUsageSource) -> Self {
        self.source = source;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TokenUsageSnapshot {
    pub model: ModelRef,
    pub phase: Option<String>,
    pub estimated_input_tokens: u32,
    pub max_input_tokens: Option<u32>,
    /// Оценка порога входных токенов, на котором workflow запускает
    /// автокомпакт истории. Питает метку на индикаторе контекста в клиентах.
    /// `None`, если автокомпакт не настроен или потолок окна неизвестен.
    pub compaction_trigger_tokens: Option<u32>,
    pub categories: Vec<TokenUsageCategory>,
    pub actual: Option<TokenUsage>,
    pub source: TokenUsageSource,
}

impl TokenUsageSnapshot {
    pub fn new(
        model: ModelRef,
        estimated_input_tokens: u32,
        categories: Vec<TokenUsageCategory>,
    ) -> Self {
        Self {
            model,
            phase: None,
            estimated_input_tokens,
            max_input_tokens: None,
            compaction_trigger_tokens: None,
            categories,
            actual: None,
            source: TokenUsageSource::Estimated,
        }
    }

    pub fn with_phase(mut self, phase: impl Into<String>) -> Self {
        self.phase = Some(phase.into());
        self
    }

    pub fn with_actual(mut self, actual: Option<TokenUsage>) -> Self {
        self.actual = actual;
        self
    }

    pub fn with_source(mut self, source: TokenUsageSource) -> Self {
        self.source = source;
        self
    }

    pub fn with_max_input_tokens(mut self, max_input_tokens: Option<u32>) -> Self {
        self.max_input_tokens = max_input_tokens;
        self
    }

    pub fn with_compaction_trigger_tokens(mut self, trigger_tokens: Option<u32>) -> Self {
        self.compaction_trigger_tokens = trigger_tokens;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub enum Event {
    SessionStarted {
        session_id: SessionId,
        cwd: PathBuf,
        model: Option<ModelRef>,
        session_dir: Option<PathBuf>,
    },
    TurnStarted {
        session_id: SessionId,
        thread_id: ThreadId,
        turn_id: TurnId,
    },
    TaskReceived {
        task: AgentTask,
    },
    /// Пользователь отправил сообщение, пока root turn уже выполнялся.
    /// Runtime владеет очередью и позже выберет steering или follow-up.
    SteeringQueued {
        message_id: MessageId,
        text: String,
        queued_count: usize,
    },
    /// Изменён текст ещё не доставленного сообщения, id и порядок сохранены.
    SteeringEdited {
        message_id: MessageId,
        text: String,
        queued_count: usize,
    },
    /// Сообщение удалено из очереди до доставки модели.
    SteeringRemoved {
        message_id: MessageId,
        queued_count: usize,
    },
    /// Очередное сообщение доставлено модели как обычное user-attributed
    /// сообщение. `kind` фиксирует, попало ли оно в текущий turn или открыло
    /// следующий после settlement.
    SteeringDelivered {
        message_id: MessageId,
        text: String,
        images: Vec<ImageRef>,
        kind: SteeringDeliveryKind,
        queued_count: usize,
    },
    ContextBuilt {
        chunks: usize,
        token_estimate: Option<u32>,
    },
    ModelRequestPrepared {
        model: ModelRef,
    },
    ModelResponseReceived {
        finish_reason: FinishReason,
    },
    TokenUsageUpdated {
        usage: TokenUsageSnapshot,
    },
    HistoryCompactionStarted {
        reason: Option<String>,
        input_messages: usize,
        token_estimate: Option<u32>,
        trigger_tokens: Option<u32>,
    },
    HistoryCompactionCompleted {
        report: HistoryCompactionReport,
    },
    HistoryCompactionFailed {
        reason: Option<String>,
        input_messages: usize,
        token_estimate: Option<u32>,
        trigger_tokens: Option<u32>,
        message: String,
    },
    /// Частичный текстовый chunk от модели во время стрима. Эмитится по
    /// мере прихода SSE-event'ов из провайдера, до финального
    /// `ModelResponseReceived`. UI использует для in-place append;
    /// persistence по умолчанию пропускает (см. `FilteredEventSink`).
    AssistantTextDelta {
        /// UTF-8 byte offset within this item's presentation text.
        offset: usize,
        message_id: MessageId,
        phase: Option<MessagePhase>,
        text: String,
    },
    /// Полный текст одного assistant item, не terminal output всего turn.
    /// Тот же id используется в canonical history и при восстановлении UI.
    AssistantMessageCompleted {
        message_id: MessageId,
        phase: Option<MessagePhase>,
        text: String,
    },
    /// Readable reasoning is a separate display channel for the same item.
    AssistantReasoningTextDelta {
        message_id: MessageId,
        /// UTF-8 byte offset within the item's readable reasoning.
        offset: usize,
        text: String,
    },
    /// Authoritative readable reasoning, excluding opaque provider data.
    AssistantReasoningMessageCompleted {
        message_id: MessageId,
        text: String,
    },
    /// Частичные аргументы tool call'а от модели. Приходит построчно
    /// через SSE, дополняет `AssistantTextDelta` при stream'е ответа
    /// со смешанным содержимым.
    AssistantToolArgsDelta {
        call_id: CallId,
        args_delta: String,
    },
    /// Anonymous provider summary/status, without a canonical display item.
    AssistantReasoningDelta {
        text: String,
    },
    ToolCallRequested {
        call: ToolCall,
        /// Host-assigned owner of a delegated tool invocation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<CallId>,
    },
    /// Host-owned projection of the invocation admitted after hooks and policy.
    ToolCallResolved {
        call: ToolCall,
    },
    ApprovalRequested {
        call_id: CallId,
        reason: String,
    },
    ApprovalResolved {
        call_id: CallId,
        approved: bool,
    },
    ToolTerminalBound {
        call_id: CallId,
        terminal: crate::contracts::ToolTerminalRef,
    },
    ToolFinished {
        result: ToolResult,
    },
    /// Дочерний агентский цикл запущен slot'ом `subagent`. События самого
    /// цикла эмитятся под `child_thread_id` — клиенты группируют по нему
    /// вложенную активность.
    SubagentStarted {
        role: String,
        description: Option<String>,
        child_thread_id: ThreadId,
    },
    /// The process peer has supplied its actual durable session identity.
    SubagentSessionBound {
        child_thread_id: ThreadId,
        session_id: SessionId,
        session_dir: PathBuf,
    },
    /// Дочерний цикл завершён, summary вернулся родителю. `status` —
    /// snake_case значение `AgentLifecycleStatus` ("completed", "cancelled", ...);
    /// строка, а не enum, чтобы domain не зависел от contracts.
    SubagentFinished {
        role: String,
        status: String,
        iterations: u32,
        child_thread_id: ThreadId,
    },
    TurnFinished {
        output: AgentOutput,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_usage_snapshot_uses_explicit_source() {
        let estimated = TokenUsageSnapshot::new(
            ModelRef::new("test", "model"),
            10,
            vec![TokenUsageCategory::new("messages", 10)],
        );
        assert_eq!(estimated.source, TokenUsageSource::Estimated);

        let mixed = TokenUsageSnapshot::new(
            ModelRef::new("test", "model"),
            10,
            vec![TokenUsageCategory::new("messages", 10)],
        )
        .with_actual(Some(TokenUsage::new(11, 2)))
        .with_source(TokenUsageSource::Mixed);
        assert_eq!(mixed.source, TokenUsageSource::Mixed);

        let provider = TokenUsageSnapshot::new(ModelRef::new("test", "model"), 0, Vec::new())
            .with_actual(Some(TokenUsage::new(11, 2)))
            .with_source(TokenUsageSource::Provider);
        assert_eq!(provider.source, TokenUsageSource::Provider);
    }

    #[test]
    fn token_usage_category_requires_source_on_wire() {
        serde_json::from_value::<TokenUsageCategory>(
            serde_json::json!({ "name": "messages", "tokens": 10 }),
        )
        .expect_err("token usage category source is required");
    }
}
