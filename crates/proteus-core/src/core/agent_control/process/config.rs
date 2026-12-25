//! Validation and public profile projection for top-level `agent_control`.

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result, bail};
use tokio::sync::Semaphore;

use crate::{
    contracts::{AgentIsolation, AgentProfile},
    core::{AgentProfileConfig, AgentProfileExecution},
};

pub(super) type ProcessRoleConfig = AgentProfileConfig;

/// Set only by the parent host when it creates a process peer. Request/tool
/// metadata cannot replenish an inherited execution budget.
pub(super) const DEPTH_BUDGET_ENV: &str = "PROTEUS_AGENT_CONTROL_REMAINING_DEPTH";

pub(super) fn effective_depth_budget(configured: u64) -> Result<u64> {
    match std::env::var(DEPTH_BUDGET_ENV) {
        Ok(inherited) => inherited
            .parse::<u64>()
            .map(|remaining| configured.min(remaining))
            .with_context(|| {
                format!("invalid inherited agent-control depth budget: {DEPTH_BUDGET_ENV}")
            }),
        Err(std::env::VarError::NotPresent) => Ok(configured),
        Err(error) => Err(error).context("invalid inherited agent-control depth budget"),
    }
}

fn parse_isolation(value: Option<&str>) -> Result<AgentIsolation> {
    match value {
        None => Ok(AgentIsolation::None),
        Some("worktree") => Ok(AgentIsolation::Worktree),
        Some(other) => bail!("unknown isolation value: {other} (expected \"worktree\")"),
    }
}

/// One registry owns validated role declarations; profile discovery projects
/// only the public subset, in the order supplied by the author.
pub(super) struct RoleRegistry {
    by_name: HashMap<String, usize>,
    ordered: Vec<RoleState>,
}

pub(super) struct RoleState {
    pub(super) config: ProcessRoleConfig,
    isolation: AgentIsolation,
    // Bound process leases to the existing per-role cap.
    pub(super) permits: Arc<Semaphore>,
}

impl RoleRegistry {
    pub(super) fn build(roles: Vec<ProcessRoleConfig>) -> Result<Self> {
        let mut by_name = HashMap::with_capacity(roles.len());
        let mut validated = Vec::with_capacity(roles.len());
        for role in roles {
            if role.name.trim().is_empty() {
                bail!("agent profile name must not be empty");
            }
            if role.config.trim().is_empty() {
                bail!("agent profile {} must set a child config", role.name);
            }
            if role.execution == AgentProfileExecution::Workflow
                && (!role.args.is_empty() || role.model.is_some())
            {
                bail!(
                    "detached workflow role {} must set its model in the child config and cannot use peer arguments",
                    role.name
                );
            }
            if by_name.insert(role.name.clone(), validated.len()).is_some() {
                bail!("duplicate agent profile: {}", role.name);
            }
            let isolation = parse_isolation(role.isolation.as_deref())
                .with_context(|| format!("agent profile {}", role.name))?;
            validated.push((role, isolation));
        }
        let ordered = validated
            .into_iter()
            .map(|(config, isolation)| RoleState {
                permits: Arc::new(Semaphore::new(config.effective_max_processes())),
                config,
                isolation,
            })
            .collect();
        Ok(Self { by_name, ordered })
    }

    pub(super) fn get(&self, name: &str) -> Option<&RoleState> {
        self.by_name
            .get(name)
            .map(|position| &self.ordered[*position])
    }

    pub(super) fn profiles(&self) -> Vec<AgentProfile> {
        self.ordered
            .iter()
            .map(|role| {
                AgentProfile::new(role.config.name.clone(), role.config.description.clone())
                    .with_parallel_safe(role.config.parallel_safe)
                    .with_isolation(role.isolation)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(name: &str, config: &str) -> ProcessRoleConfig {
        ProcessRoleConfig {
            name: name.to_owned(),
            description: "Explorer".to_owned(),
            execution: AgentProfileExecution::Session,
            inherit_permission_mode: false,
            config: config.to_owned(),
            model: None,
            args: Vec::new(),
            parallel_safe: false,
            isolation: None,
            max_processes: None,
            timeout_ms: None,
            max_summary_bytes: None,
        }
    }

    #[test]
    fn projects_only_control_plane_profile_fields() {
        let mut configured = role("explore", "codex-explorer");
        configured.parallel_safe = true;
        configured.timeout_ms = Some(60_000);
        configured.max_summary_bytes = Some(2_048);

        let profiles = RoleRegistry::build(vec![configured]).unwrap().profiles();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "explore");
        assert!(profiles[0].parallel_safe);
    }

    #[test]
    fn missing_child_config_and_duplicates_are_rejected() {
        assert!(RoleRegistry::build(vec![role("explore", "  ")]).is_err());
        let duplicate = role("explore", "codex-explorer");
        assert!(RoleRegistry::build(vec![duplicate.clone(), duplicate]).is_err());
    }
}
