use crate::model_standard::MessagePhase;
use serde_json::Value;

/// A page of one immutable display projection. Positions address that revision only.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppTranscriptPage {
    pub revision: String,
    pub start: usize,
    pub total: usize,
    pub messages: Vec<AppTranscriptMessage>,
    pub base: Option<AppTranscriptBase>,
}

/// Zero-based positions of the user rows in one immutable display revision.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppTranscriptTurns {
    pub revision: String,
    pub total: usize,
    pub user_rows: Vec<usize>,
}

/// Older completed rows exist before this position in the named display revision.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppTranscriptCursor {
    pub revision: String,
    pub before: usize,
    pub base: Option<AppTranscriptBase>,
}

/// Prefix verified byte-for-byte against the previous display projection.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppTranscriptBase {
    pub revision: String,
    pub common_prefix: usize,
}

/// Direct, completed model calls in one root response block. Counters are
/// independent: absent provider data is not zero, and missing timestamps
/// suppress the rate but not the reported output count.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AppTurnMetrics {
    pub models: Vec<crate::domain::ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppTranscriptMessage {
    pub message_id: Option<crate::domain::MessageId>,
    /// First recorded creation time in Unix milliseconds. Persisted rows use
    /// canonical journal time; unavailable source dates stay unknown.
    pub timestamp_ms: Option<i64>,
    pub phase: Option<MessagePhase>,
    /// Display channel: user, assistant, system, or readable provider reasoning.
    /// Reasoning and assistant rows may share a message_id; identity includes role.
    pub role: String,
    pub text: String,
    pub images: Vec<crate::domain::ImageRef>,
    pub tool: Option<AppTranscriptTool>,
    pub subagent: Option<AppTranscriptSubagent>,
    /// Текст ещё стримится: сообщение — живой прогресс незавершённого хода
    /// (см. turn_progress), клиент продолжает дописывать в него дельты.
    pub streaming: bool,
    /// On the last non-user row before steering or root turn settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_metrics: Option<Box<AppTurnMetrics>>,
}

impl AppTranscriptMessage {
    /// The same system row for live progress and the committed history mutation.
    pub fn compaction_notice(
        report: &crate::domain::HistoryCompactionReport,
        timestamp_ms: Option<i64>,
    ) -> Option<Self> {
        report.changed.then(|| Self {
            timestamp_ms,
            message_id: None,
            phase: None,
            role: "system".into(),
            text: if report.reason.as_deref() == Some("manual") {
                "Контекст сжат"
            } else {
                "Контекст автоматически сжат"
            }
            .into(),
            images: Vec::new(),
            tool: None,
            subagent: None,
            streaming: false,
            turn_metrics: None,
        })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppTranscriptTool {
    /// Immediate tool caller, if the host admitted this as a delegated call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<crate::domain::CallId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<crate::contracts::ToolTerminalRef>,
    pub call_id: String,
    pub name: String,
    pub args: Value,
    /// Аргументы после hooks и policy, прошедшие к исполнению. `args`
    /// сохраняет исходный запрос модели.
    pub effective_args: Option<Value>,
    pub status: String,
    pub result: Option<String>,
    /// Metadata результата как есть (`ToolResult.metadata`): core не знает
    /// конкретных tools, а клиенты по ней строят спец-рендеры (например,
    /// карточку субагента из результата `task`).
    pub metadata: Value,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppTranscriptSubagent {
    pub child_thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<AppSubagentSession>,
    pub role: String,
    pub description: Option<String>,
    pub status: String,
    pub iterations: Option<u32>,
    pub tools: Vec<AppTranscriptTool>,
}

/// Authoritative durable child session. An unbound task has no session link.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSubagentSession {
    pub session_id: crate::domain::SessionId,
    pub session_dir: std::path::PathBuf,
}

/// Latest accepted tool row in one source-validated display revision.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppLatestToolState {
    pub revision: String,
    pub tool: Option<AppToolState>,
}

/// Compact tool input state; output bodies and rendering metadata are excluded.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppToolState {
    pub call_id: String,
    pub name: String,
    pub status: String,
    pub args: Value,
    pub effective_args: Option<Value>,
}

impl From<&AppTranscriptTool> for AppToolState {
    fn from(tool: &AppTranscriptTool) -> Self {
        Self {
            call_id: tool.call_id.clone(),
            name: tool.name.clone(),
            status: tool.status.clone(),
            args: tool.args.clone(),
            effective_args: tool.effective_args.clone(),
        }
    }
}
