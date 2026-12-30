mod agent_control;
pub(crate) mod agent_plugins;
mod agent_tool;
mod approval;
mod assembly;
mod bound_context;
mod bound_model;
mod bound_tools;
mod cancellation;
mod config;
mod context_preparation;
pub(crate) mod model_session_options;
pub(crate) use config::{CONFIG_BUILDER_OVERLAY, config_files, json_child};
mod config_snapshot;
pub(crate) mod core_slots;
mod eval_report;
mod event_store;
mod execution_hooks;
mod extension_operations;
mod model_call_scope;
mod model_context;
pub(crate) mod model_residency;
mod model_service;
mod module_catalog;
mod permission_mode;
pub(crate) mod projection;
mod prompt_replay;
mod provider_hosted_tools;
mod registry;
mod runtime;
mod session_journal;
mod session_store;
mod tool_terminal_binding;
mod topology;
pub(crate) use topology::runtime_managed_tool;
mod topology_render;
mod unary;
pub use unary::UnaryProcessClient;
mod user_input;
pub(crate) mod workflow_host;

pub use agent_control::AgentControlRuntime;
pub(crate) use agent_control::{PROCESS_PEER_EVENTS_ENV, process_peer_observes};
pub(crate) use agent_tool::execute_agent_tool;
pub use approval::HeadlessApprovalTransport;
pub use assembly::{
    ASSEMBLY_PLAN_SCHEMA_VERSION, AssemblyCheck, AssemblyCheckSeverity, AssemblyComponentPlan,
    AssemblyExportPlan, AssemblyExportUse, AssemblyModelPlan, AssemblyModuleSource, AssemblyPlan,
    AssemblySlotPlan, AssemblyToolsPlan, PreparedAssembly, render_assembly_plan,
};
pub use bound_model::{BoundModel, ModelExecutionBinding};
pub use bound_tools::{BoundTools, ToolExecutionBinding};
pub use config::{
    AgentControlConfig, AgentControlSurface, AgentProfileConfig, AgentProfileExecution, AppConfig,
    AppServerConfig, BehaviorSourceMetadata, ConfiguredMcpServerConfig, DisabledComponent,
    EventLogConfig, InstructionSourceConfig, ModelConfig, ModelSourceMetadata, ModulesConfig,
    PermissionsConfig, ProcessEnvironmentConfig, ProfileConfig, PromptCommandConfig,
    ProviderProfileConfig, RuntimeConfig, SourceModelRole, StandaloneAggregate,
    StandaloneOperationsConfig, StandaloneStorage, ToolsConfig, config_reference, config_selection,
    expand_user_path, physical_config_path, selected_config_value_mut,
};
pub(crate) use config::{ConfigInputs, ModelSourceEdits, RoleTargetError, with_config_selection};
pub use config_snapshot::{
    CONFIG_SNAPSHOT_FILE, SessionConfigModules, SessionConfigSnapshot, SessionConfigTool,
};
pub use eval_report::{EvalReport, read_eval_report};
pub use event_store::InMemoryEventStore;
pub use execution_hooks::RuntimeHookChain;
pub use module_catalog::{ModuleCatalog, ModuleCatalogEntrySummary};
pub use prompt_replay::{
    PROMPT_REPLAY_REPORT_SCHEMA_VERSION, PromptReplayCounts, PromptReplayNames,
    PromptReplayOptions, PromptReplayOutcomeStatus, PromptReplayOutcomeSummary, PromptReplayReport,
    PromptReplaySource, PromptReplayUsage, replay_prompt,
};
pub use provider_hosted_tools::register_provider_hosted_tools;
pub use registry::RuntimeRegistry;
pub use runtime::{
    AgentRuntime, AgentRuntimeBuilder, ModuleEpoch, RuntimeReloadReport, RuntimeSnapshot,
    config_store_root, event_log_path,
};
#[cfg(test)]
pub(crate) use session_journal::ModelMessageRecorded;
pub use session_journal::{
    ContextRequestRecorded, ContextResponseRecorded, DEFAULT_BLOB_THRESHOLD_BYTES, HistoryMutated,
    HistoryMutationKind, JOURNAL_FILE, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalKind,
    JournalProjection, JournalRecord, ModelRequestRecorded, ModelResponseOutcome,
    ModelResponseRecorded, SessionExecutionRecorder, SessionToolExecutionRecorder,
    ToolCallRecordPhase, ToolCallRecorded, ToolResultRecorded, TurnOpened, TurnSettled,
    TurnSettlementStatus,
};
pub(crate) use session_journal::{JournalReadCursor, JournalReadSnapshot, history_message_sha256};
pub(crate) use session_journal::{history_requires_full_display, is_display_kind};
pub(crate) use session_store::canonicalize_session_dir_ref;
pub(crate) use session_store::list_display_session_summaries;
pub(crate) use session_store::read_cache as session_read_cache;
#[cfg(unix)]
pub(crate) use session_store::subscribe_catalog_updates;
pub(crate) use session_store::{
    CompactTextRow, DisplayRecords, DisplayRestore, DisplayRows, PendingRows, PrefixIdentities,
    PreparedSession, RefreshedDisplay, SealedDisplayCapture, SessionReadView,
    SessionTranscriptAppend, StagedRenderRecord, StagedTextRow, TranscriptRowRef,
    delete_stored_session, prepare_latest_workspace_session, session_storage_binding,
    transcript_role,
};
pub use session_store::{
    SessionStore, StorageService, canonicalize_session_dir_path, configured_session_storage,
    decode_workspace_path, delete_workspace_session, encode_workspace_path,
    list_session_locations_for_audit, list_session_summaries, list_session_summaries_for_audit,
    list_workspace_session_summaries,
};
pub(crate) use topology::missing_catalog_module;
pub use topology::{
    ModelTopology, ModuleSourceTopology, ModuleTopology, SlotTopology, ToolTopology,
    TopologyBuildInput, TopologyEdge, TopologySnapshot, TopologyWarning, build_topology_snapshot,
};
pub use topology_render::{
    render_topology_map, render_topology_markdown, render_topology_mermaid,
    render_topology_runtime_mermaid, render_topology_runtime_path, render_topology_table,
};
pub use user_input::HeadlessUserInputTransport;

pub(crate) use approval::{CachedApprovalTransport, ChannelApprovalTransport, PendingApproval};
pub(crate) use assembly::catalog_module_source;
pub(crate) use event_store::JsonlEventStore;
pub(crate) use model_service::ModelService;
pub(crate) use module_catalog::{ModuleBuildContext, ToolInventory, ToolListing};
pub(crate) use permission_mode::ModeAwarePolicy;
pub(crate) use runtime::{
    BehaviorSelection, ModelNameScope, PreparedUserMessage, QueuedMessagesSnapshot,
    ReservedRunCompletion, RuntimeExecutionState, SteeringQueueReceipt, UserMessageReservation,
    UserMessageReservationAttempt,
};
pub(crate) use user_input::{
    AttributedUserInputTransport, ChannelUserInputTransport, PendingUserInput,
};

pub(crate) use runtime::turn_settlement_status;

pub(crate) use session_store::summarize_context_history;
