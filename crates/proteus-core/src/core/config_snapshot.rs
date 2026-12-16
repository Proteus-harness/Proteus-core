use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    core::{AppConfig, ModulesConfig, RuntimeRegistry},
    domain::{ModelRef, PermissionMode, ReasoningConfig, ToolSpec},
};

pub const CONFIG_SNAPSHOT_FILE: &str = "config_snapshot.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionConfigSnapshot {
    pub schema_version: u32,
    pub ts: u64,
    pub profile_name: String,
    pub active_provider: Option<String>,
    pub model: Option<ModelRef>,
    pub reasoning: ReasoningConfig,
    pub modules: SessionConfigModules,
    pub agent_control_surface: String,
    pub tools: Vec<SessionConfigTool>,
    pub permission_mode_default: PermissionMode,
    /// Actual approval transport capability captured for this execution.
    pub approval_available: bool,
}

pub type SessionConfigModules = ModulesConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionConfigTool {
    pub source: String,
    pub spec: ToolSpec,
    pub model_visible: bool,
}

impl SessionConfigTool {
    pub(crate) fn capture(registry: &crate::contracts::ToolRegistry) -> Vec<Self> {
        // Live specs may now share a name or report another registration's
        // key. Keep their actual owner through the same name/label ordering
        // as ToolRegistry::entries(), then sample visibility in that order.
        let mut rows = registry
            .iter()
            .map(|entry| (entry.tool.spec(), entry.source.label(), &entry.tool))
            .collect::<Vec<_>>();
        rows.sort_by(|(a, left, _), (b, right, _)| {
            a.name.cmp(&b.name).then_with(|| left.cmp(right))
        });
        rows.into_iter()
            .map(|(spec, source, tool)| Self {
                source,
                model_visible: tool.model_visible(),
                spec,
            })
            .collect()
    }
}

impl SessionConfigSnapshot {
    pub const SCHEMA_VERSION: u32 = 8;

    pub fn from_runtime_config(
        config: &AppConfig,
        registry: &RuntimeRegistry,
        permission_mode_default: PermissionMode,
        approval_available: bool,
    ) -> Self {
        let tools = SessionConfigTool::capture(&registry.tools);
        Self {
            schema_version: Self::SCHEMA_VERSION,
            ts: unix_timestamp_ms(),
            profile_name: config.profile.name.clone(),
            active_provider: config.active_provider.clone(),
            model: registry.model_config.as_ref().map(|cfg| cfg.model_ref()),
            reasoning: registry
                .model_config
                .as_ref()
                .map(|cfg| cfg.reasoning.clone())
                .unwrap_or_default(),
            modules: ModulesConfig {
                hooks: config.available_hooks().cloned().collect(),
                ..config.modules.clone()
            },
            agent_control_surface: config.agent_control.surface.as_str().to_owned(),
            tools,
            permission_mode_default,
            approval_available,
        }
    }
}

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or(0)
}
