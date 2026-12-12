//! Per-chat behavior selection. The current profile remains the authority for
//! every overlay definition.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

use super::{AppServerEvent, AppServerHandle, prepare_assembly};
use crate::{
    core::{AppConfig, InstructionSourceConfig, PreparedAssembly, SessionConfigSnapshot},
    domain::PermissionMode,
    model_standard::InstructionKind,
};

const FILE: &str = "behavior-selection.json";
pub(super) const DEFAULT: &str = "_default";

pub(super) enum PermissionUpdate {
    Session(PermissionMode),
    Remember(PermissionMode),
    Inherit(Option<PermissionMode>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionPreference {
    profile_default: PermissionMode,
    mode: PermissionMode,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub(super) selected: Option<String>,
    pub(super) permission_override: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile_permission_default: Option<PermissionMode>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored<S = Selection> {
    binding: String,
    selection: S,
}

fn binding(server: &AppServerHandle) -> Result<String> {
    Ok(serde_json::to_string(&(
        server
            .config_path
            .as_deref()
            .map(super::session_selection::resolved_path)
            .transpose()?,
        &server.cwd,
    ))?)
}

pub(super) fn resolved(selection: Selection, config: &AppConfig) -> Selection {
    if selection
        .selected
        .as_ref()
        .is_some_and(|id| !config.modes.contains_key(id))
        || selection
            .profile_permission_default
            .is_some_and(|mode| mode != config.permissions.mode)
    {
        return Selection::default();
    }
    selection
}

pub(super) fn overlay(config: &AppConfig, selection: &Selection) -> AppConfig {
    let mut effective = config.clone();
    if let Some(definition) = selection
        .selected
        .as_ref()
        .and_then(|id| config.modes.get(id))
    {
        if let Some(tools) = &definition.tools {
            effective.tools.enabled = tools.clone();
            effective.behavior_tools = Some(tools.clone());
        }
        if let Some(hooks) = &definition.hooks {
            effective.modules.hooks = hooks.clone();
        }
        if let Some(mode) = definition.permission_mode {
            effective.permissions.mode = mode;
        }
        if let Some(text) = &definition.instructions {
            // This overlay adds exactly one final instruction. Avoid retaining
            // spare capacity when the effective config becomes the assembly.
            effective.instructions.reserve_exact(1);
            effective.instructions.push(InstructionSourceConfig {
                kind: InstructionKind::UserPreference,
                text: Some(text.clone()),
                file: None,
                priority: 100,
            });
        }
    }
    if let Some(mode) = selection.permission_override {
        effective.permissions.mode = mode;
    }
    effective
}

pub(super) async fn current_selection(server: &AppServerHandle, baseline: &AppConfig) -> Selection {
    resolved(server.behavior.read().await.clone(), baseline)
}

pub(super) async fn prepare(
    server: &AppServerHandle,
    config: &Arc<AppConfig>,
    selected: &Selection,
) -> Result<PreparedAssembly> {
    let effective = if *selected == Selection::default() {
        config.clone()
    } else {
        Arc::new(overlay(config, selected))
    };
    effective.validate_semantics()?;
    match super::session_model::stored(server, config).await? {
        super::session_model::Stored::Current(model) => {
            super::session_model::prepare_saved(server, &effective, &model).await
        }
        _ => prepare_assembly(effective, &server.cwd, server.config_path.as_deref()).await,
    }
}

fn selection_value(binding: String, selected: &Selection) -> Result<serde_json::Value> {
    let stored = Stored {
        binding,
        selection: selected,
    };
    ensure!(
        crate::json_size::encoded_len(&stored, super::session_selection::MAX_BYTES as usize)
            .is_some(),
        "behavior selection exceeds its size limit"
    );
    Ok(serde_json::to_value(stored)?)
}

async fn persist(server: &AppServerHandle, selected: &Selection) -> Result<()> {
    let Some(store) = server.runtime.session_store() else {
        return Ok(());
    };
    store
        .write_metadata(FILE, selection_value(binding(server)?, selected)?)
        .await
}

/// Metadata is cleared before the source commit so a crash can only conservatively
/// lose a selection. Ordinary source failures restore exact previous metadata.
pub(super) async fn commit_profile<F, Fut>(
    server: &AppServerHandle,
    invalidate: bool,
    commit: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if !invalidate {
        return Box::pin(commit()).await;
    }
    persist_with_commit(server, &Selection::default(), commit).await
}

async fn persist_with_commit<F, Fut>(
    server: &AppServerHandle,
    selected: &Selection,
    commit: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let Some(store) = server.runtime.session_store() else {
        return Box::pin(commit()).await;
    };
    let value = selection_value(binding(server)?, selected)?;
    let previous = store.read_metadata_document(FILE).await?;
    let document = store
        .compare_exchange_metadata(
            FILE.to_owned(),
            previous.as_ref().map(|document| document.etag.clone()),
            Some(value),
        )
        .await?
        .context("behavior selection write did not return a document")?;
    if let Err(error) = Box::pin(commit()).await {
        let rollback = store
            .compare_exchange_metadata(
                FILE.to_owned(),
                Some(document.etag),
                previous.map(|document| document.value),
            )
            .await;
        return match rollback {
            Ok(_) => Err(error),
            Err(rollback) => Err(error.context(format!(
                "behavior selection rollback also failed: {rollback:#}"
            ))),
        };
    }
    Ok(())
}

fn permission_preference_path(
    server: &AppServerHandle,
    baseline: &AppConfig,
) -> Result<Option<PathBuf>> {
    server
        .config_path
        .as_deref()
        .map(|path| {
            super::session_selection::profile_preference_path(
                &baseline.profile.name,
                path,
                "permission-selections",
                None,
            )
        })
        .transpose()
}

async fn inherited_permission(
    server: &AppServerHandle,
    baseline: &AppConfig,
) -> Result<Option<PermissionMode>> {
    let Some(path) = permission_preference_path(server, baseline)? else {
        return Ok(None);
    };
    let profile_default = baseline.permissions.mode;
    tokio::task::spawn_blocking(move || {
        let Some(bytes) = super::session_selection::read_bytes(&path)? else {
            return Ok(None);
        };
        let saved: PermissionPreference = serde_json::from_slice(&bytes)?;
        Ok((saved.profile_default == profile_default
            && PermissionMode::SELECTABLE.contains(&saved.mode))
        .then_some(saved.mode))
    })
    .await
    .context("permission preference reader failed")?
}

async fn apply(server: &AppServerHandle, selected: Selection, write: bool) -> Result<()> {
    let runs = server.runs.lock().await;
    runs.ensure_idle_for_model_configuration()?;
    let path_lock = server
        .config_path
        .as_deref()
        .map(super::config_builder::path_lock)
        .transpose()?;
    let _path_guard = match path_lock {
        Some(lock) => Some(lock.lock_owned().await),
        None => None,
    };
    let _transition = server.settings_transition.lock().await;
    let baseline = server.config.read().await.clone();
    if write {
        ensure!(
            selected
                .selected
                .as_ref()
                .is_none_or(|id| baseline.modes.contains_key(id)),
            "behavior mode was removed; refresh settings"
        );
    }
    let selected = resolved(selected, &baseline);
    let assembly = prepare(server, &baseline, &selected).await?;
    let effective = assembly.plan().config();
    let mode = effective.permissions.mode;
    let (_, model, reasoning, _) = server.runtime.configuration_view().await;
    let snapshot = SessionConfigSnapshot::from_runtime_config(
        effective,
        assembly.registry(),
        mode,
        server.runtime.approval_available(),
    );
    let report = server
        .runtime
        .reload_assembly_with_commit(
            assembly,
            Some(snapshot),
            model,
            Some(mode),
            Some(reasoning),
            || async {
                if write {
                    persist(server, &selected).await?;
                }
                Ok(())
            },
        )
        .await?;
    *server.behavior.write().await = selected;
    let _ = server.events.send(AppServerEvent::ModulesReloaded {
        old_epoch: report.old_epoch,
        new_epoch: report.new_epoch,
        tool_names: report.tool_names,
    });
    Ok(())
}

impl AppServerHandle {
    pub(super) async fn set_behavior_mode(&self, id: String) -> Result<()> {
        let server = self.clone();
        tokio::spawn(async move {
            let baseline = server.config.read().await;
            ensure!(
                id == DEFAULT || baseline.modes.contains_key(&id),
                "unknown behavior mode {id:?}"
            );
            drop(baseline);
            apply(
                &server,
                Selection {
                    selected: (id != DEFAULT).then_some(id),
                    ..Selection::default()
                },
                true,
            )
            .await
        })
        .await
        .context("behavior selection task failed")?
    }

    pub(super) async fn set_behavior_permission(&self, update: PermissionUpdate) -> Result<()> {
        let server = self.clone();
        tokio::spawn(async move {
            let _transition = server.settings_transition.lock().await;
            let baseline = server.config.read().await.clone();
            let (mode, remember) = match update {
                PermissionUpdate::Session(mode) => (mode, false),
                PermissionUpdate::Remember(mode) => {
                    (mode, PermissionMode::SELECTABLE.contains(&mode))
                }
                PermissionUpdate::Inherit(fallback) => {
                    let saved = match inherited_permission(&server, &baseline).await {
                        Ok(saved) => saved,
                        Err(error) => {
                            eprintln!(
                                "warning: could not restore permission preference: {error:#}"
                            );
                            None
                        }
                    };
                    let Some(mode) = saved.or(fallback) else {
                        return Ok(());
                    };
                    if server.permission_mode().await == mode {
                        return Ok(());
                    }
                    (mode, false)
                }
            };
            let previous = server.behavior.read().await.clone();
            let mut selected = resolved(previous.clone(), &baseline);
            if baseline.modes.is_empty() {
                let overrides_profile = mode != baseline.permissions.mode;
                selected.permission_override = overrides_profile.then_some(mode);
                selected.profile_permission_default =
                    overrides_profile.then_some(baseline.permissions.mode);
            } else {
                selected.permission_override = Some(mode);
                selected.profile_permission_default = None;
            }
            server
                .runtime
                .set_permission_mode_with_commit(mode, || async {
                    if remember && let Some(path) = permission_preference_path(&server, &baseline)?
                    {
                        let state = PermissionPreference {
                            profile_default: baseline.permissions.mode,
                            mode,
                        };
                        let publish = || async move {
                            tokio::task::spawn_blocking(move || {
                                super::session_selection::atomic_write(
                                    &path,
                                    &serde_json::to_vec(&state)?,
                                )
                            })
                            .await
                            .context("permission preference writer failed")?
                        };
                        if selected != previous {
                            persist_with_commit(&server, &selected, publish).await?;
                        } else {
                            publish().await?;
                        }
                    } else if selected != previous {
                        persist(&server, &selected).await?;
                    }
                    Ok(())
                })
                .await?;
            *server.behavior.write().await = selected;
            Ok(())
        })
        .await
        .context("permission selection task failed")?
    }
}

pub(super) async fn restore(server: &AppServerHandle, fresh: bool) -> Result<()> {
    if fresh {
        return Ok(());
    }
    let Some(store) = server.runtime.session_store() else {
        return Ok(());
    };
    let stored: Option<Stored> = super::session_selection::read_session(store, FILE).await?;
    if let Some(stored) = stored {
        let baseline = server.config.read().await.clone();
        if stored.binding == binding(server)? {
            let selected = resolved(stored.selection.clone(), &baseline);
            if selected != stored.selection {
                // Invalidate the old selection on disk before a later config
                // change can bring it back.
                persist(server, &selected).await?;
            }
            if selected.selected.is_some() {
                apply(server, selected, false).await?;
            } else if let Some(mode) = selected.permission_override {
                server
                    .runtime
                    .set_permission_mode_with_commit(mode, || async { Ok(()) })
                    .await?;
                *server.behavior.write().await = selected;
            }
        }
    }
    Ok(())
}

pub(super) async fn setting(
    server: &AppServerHandle,
) -> Option<proteus_contracts::app_protocol::settings::SessionSetting> {
    let (baseline, selected) = {
        let baseline = server.config.read().await;
        if baseline.modes.is_empty() {
            return None;
        }
        let selection = current_selection(server, &baseline).await;
        (baseline.clone(), selection.selected)
    };
    // The formatter works from an owned snapshot, not the live config lock.
    Some(render_setting(&baseline.modes, selected))
}

fn render_setting(
    modes: &std::collections::BTreeMap<String, crate::domain::BehaviorModeDefinition>,
    selected: Option<String>,
) -> proteus_contracts::app_protocol::settings::SessionSetting {
    use proteus_contracts::app_protocol::settings::{
        SessionSetting, SessionSettingChoice, SessionSettingControl,
    };
    let mut options = Vec::with_capacity(1 + modes.len());
    options.push(SessionSettingChoice {
        value: DEFAULT.into(),
        name: "Из конфига".into(),
        description: None,
    });
    options.extend(modes.iter().map(|(id, definition)| SessionSettingChoice {
        value: id.clone(),
        name: definition.title.clone().unwrap_or_else(|| id.clone()),
        description: None,
    }));
    SessionSetting {
        id: "behavior_mode".into(),
        name: "Режим поведения".into(),
        category: Some("behavior".into()),
        control: SessionSettingControl::Select {
            value: selected.unwrap_or_else(|| DEFAULT.into()),
            options,
        },
    }
}

#[cfg(test)]
mod tests;
