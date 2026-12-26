//! Exact model routing scoped to one durable session.
//! The profile and its shared last-choice preference remain the source baseline.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::AppServerHandle;
use crate::{
    contracts::PROCESS_MODEL_DESCRIBE_METHOD,
    core::{AppConfig, PreparedAssembly, ProviderProfileConfig, RuntimeRegistry},
    domain::{ModelRef, ReasoningConfig},
    process_adapters::{ProcessInvocationError, ProcessInvocationFailure},
};

pub(super) const FILE: &str = "model-configuration.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    pub(super) binding: String,
    pub model: ModelRef,
    pub reasoning: ReasoningConfig,
    pub stream: bool,
    #[serde(default = "legacy_interactive_selection")]
    pub(super) interactive: bool,
}

fn legacy_interactive_selection() -> bool {
    true
}

pub(super) enum Stored {
    Absent,
    Invalidated,
    Disabled(Configuration),
    Current(Configuration),
}

#[derive(Clone, Copy)]
enum Admission {
    Exact,
    Picker,
    Inherit,
    Restore,
}

#[derive(Debug)]
struct ModelAbsentFromCatalog;

impl std::fmt::Display for ModelAbsentFromCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("selected model is absent from the provider catalog")
    }
}

impl std::error::Error for ModelAbsentFromCatalog {}

fn binding(config: &AppConfig, model: &ModelRef) -> Result<String> {
    let (route, components) = config.model_route_identity(&model.provider);
    crate::digest_hex::json_sha256_hex(&(
        &config.active_provider,
        config.selected_model_config()?,
        route,
        components,
    ))
}

pub(super) async fn stored(server: &AppServerHandle, baseline: &AppConfig) -> Result<Stored> {
    let Some(store) = server.runtime.session_store() else {
        return Ok(Stored::Absent);
    };
    let selected: Option<Configuration> =
        super::session_selection::read_session(store, FILE).await?;
    match selected {
        None => Ok(Stored::Absent),
        Some(selected) if selected.binding == binding(baseline, &selected.model)? => {
            // Disabling a connection preserves its export and therefore its
            // binding. Keep the saved choice dormant, never bind that route.
            if !has_route(baseline, &selected.model.provider) {
                Ok(Stored::Disabled(selected))
            } else {
                Ok(Stored::Current(selected))
            }
        }
        Some(_) => Ok(Stored::Invalidated),
    }
}

async fn persist(server: &AppServerHandle, selected: &Configuration) -> Result<()> {
    let Some(store) = server.runtime.session_store() else {
        return Ok(());
    };
    ensure!(
        crate::json_size::exact_encoded_len(selected)? as u64
            <= super::session_selection::MAX_BYTES,
        "session model configuration exceeds its size limit"
    );
    store
        .write_metadata(FILE, serde_json::to_value(selected)?)
        .await
}

async fn persist_choice(
    server: &AppServerHandle,
    baseline: &AppConfig,
    selected: &Configuration,
    remember_effort: bool,
) -> Result<()> {
    if selected.interactive
        && server
            .runtime
            .session_store()
            .is_some_and(|store| store.parent_session_id().is_none())
        && server
            .persist_scoped_profile_choice(baseline, selected, remember_effort)
            .await?
    {
        return Ok(());
    }
    persist(server, selected).await
}

/// The source (and, when relevant, its active mode) was just prepared.
/// Reuse it only if rebinding would not change any execution setting, including
/// the defaults inherited by children. Still perform normal restore admission.
pub(super) async fn restore_prepared(
    server: &AppServerHandle,
    assembly: PreparedAssembly,
    selected: &Configuration,
) -> Result<PreparedAssembly> {
    let baseline = assembly.plan().shared_config();
    let same = |current: &crate::core::ModelConfig| {
        current.provider == selected.model.provider
            && current.model == selected.model.model
            && current.reasoning == selected.reasoning
            && current.stream == selected.stream
    };
    if assembly.registry().model_config.as_ref().is_some_and(same)
        && baseline
            .agent_control
            .model_defaults
            .as_ref()
            .is_some_and(same)
    {
        validate(
            assembly.registry(),
            &baseline,
            selected,
            Admission::Restore,
            None,
        )
        .await?;
        return Ok(assembly);
    }
    prepare_saved(server, &baseline, Arc::clone(&baseline), selected).await
}

pub(super) async fn prepare_saved(
    server: &AppServerHandle,
    baseline: &AppConfig,
    effective: Arc<AppConfig>,
    selected: &Configuration,
) -> Result<PreparedAssembly> {
    prepare_with_admission(
        server,
        baseline,
        || effective,
        selected,
        Admission::Restore,
        None,
    )
    .await
    .map(|(assembly, _)| assembly)
}

async fn prepare_with_admission(
    server: &AppServerHandle,
    baseline: &AppConfig,
    with_behavior: impl FnOnce() -> Arc<AppConfig>,
    selected: &Configuration,
    admission: Admission,
    preferred_effort: Option<&Option<String>>,
) -> Result<(PreparedAssembly, Configuration)> {
    // The caller may choose only a route configured for this session. Rebinding a
    // different adapter requires a real assembly, never just a changed ModelRef.
    // A catalog-only choice gets a private binding. The authored profile
    // remains the source of truth for admission and future picker changes.
    let exact = baseline
        .active_provider
        .as_ref()
        .and_then(|id| baseline.providers.get_key_value(id))
        .into_iter()
        .chain(&baseline.providers)
        .find(|(_, profile)| {
            profile.provider == selected.model.provider && profile.model == selected.model.model
        });
    ensure!(
        has_route(baseline, &selected.model.provider),
        "selected model provider is not configured for this agent"
    );
    // Rebind the owned overlay, not a second copy of it. Admission still
    // checks the source provider list, never the route we just selected.
    let mut effective = with_behavior();
    let target = Arc::make_mut(&mut effective);
    let alias = if let Some((alias, _)) = exact {
        alias.clone()
    } else {
        // Private to this assembly. Never replace a user alias or write this
        // transient binding back to the source profile.
        let mut id = "session-model".to_owned();
        while target.providers.contains_key(&id) {
            id.push('_');
        }
        id
    };
    target.active_provider = Some(alias.clone());
    let profile = target
        .providers
        .entry(alias)
        .or_insert_with(|| ProviderProfileConfig {
            provider: selected.model.provider.clone(),
            ..Default::default()
        });
    profile.model = selected.model.model.clone();
    profile.reasoning = selected.reasoning.clone();
    profile.stream = selected.stream;
    target.agent_control.model_defaults = Some(profile.to_model_config()?);
    let assembly = server.prepare_assembly(effective).await?;
    let selected = validate(
        assembly.registry(),
        baseline,
        selected,
        admission,
        preferred_effort,
    )
    .await?;
    Ok((assembly, selected))
}

fn has_route(config: &AppConfig, provider: &str) -> bool {
    config.model_enabled(provider)
        && (config.providers.values().any(|p| p.provider == provider)
            || config.model_connections().any(|id| id == provider))
}

async fn validate(
    registry: &RuntimeRegistry,
    baseline: &AppConfig,
    selected: &Configuration,
    admission: Admission,
    preferred_effort: Option<&Option<String>>,
) -> Result<Configuration> {
    ensure!(
        !selected.model.provider.trim().is_empty() && !selected.model.model.trim().is_empty(),
        "model provider and name must not be empty"
    );
    ensure!(
        has_route(baseline, &selected.model.provider),
        "selected model provider is not configured for this agent"
    );
    if let Some(effort) = &selected.reasoning.effort {
        ensure!(
            !effort.trim().is_empty(),
            "reasoning effort must not be empty"
        );
    }
    // An alias can contribute levels only for this exact provider/model pair.
    let profiles = || {
        baseline.providers.values().filter(|profile| {
            profile.provider == selected.model.provider && profile.model == selected.model.model
        })
    };
    // None means no alias declared a list, not an explicitly rejected level.
    let listed = |effort: &str| {
        let mut options = profiles().flat_map(|profile| &profile.reasoning_efforts);
        let first = options.next()?;
        Some(first == effort || options.any(|item| item == effort))
    };
    let catalog = match admission {
        Admission::Exact => {
            let catalog = registry.model_catalog().await?;
            ensure!(
                catalog.is_some()
                    || baseline
                        .providers
                        .values()
                        .any(|p| p.provider == selected.model.provider),
                "selected model is absent from the configured provider models"
            );
            catalog
        }
        Admission::Picker => {
            let configured = profiles().next().is_some();
            let available = registry
                .model_catalog_for_choice(&selected.model.provider, configured, |catalog| {
                    catalog.models.iter().any(|entry| {
                        entry.id == selected.model.model
                            && !entry.hidden
                            && selected
                                .reasoning
                                .effort
                                .as_ref()
                                .is_none_or(|effort| entry.reasoning_efforts.contains(effort))
                    })
                })
                .await?;
            ensure!(
                configured || available.is_some(),
                "selected model is absent from the configured provider models"
            );
            available
        }
        // The saved choice passed admission before it was written. The profile
        // binding and provider descriptor are still checked during restore.
        Admission::Inherit | Admission::Restore => registry
            .cached_model_catalog(&selected.model.provider)
            .flatten(),
    };
    let mut selected = selected.clone();
    match &catalog {
        Some(catalog) => {
            let entry = catalog
                .models
                .iter()
                .find(|entry| {
                    entry.id == selected.model.model
                        && (!matches!(admission, Admission::Picker) || !entry.hidden)
                })
                .ok_or(ModelAbsentFromCatalog)?;
            if let Some(effort) = preferred_effort.filter(|effort| {
                effort
                    .as_ref()
                    .is_none_or(|effort| entry.reasoning_efforts.contains(effort))
            }) {
                selected.reasoning.effort.clone_from(effort);
            }
            if let Some(effort) = &selected.reasoning.effort {
                ensure!(
                    entry.reasoning_efforts.contains(effort),
                    "unsupported reasoning effort {effort:?} for model {:?}",
                    selected.model.model
                );
            }
        }
        None if matches!(admission, Admission::Inherit | Admission::Restore) => {}
        None => {
            // With no declarations, the configuration doesn't restrict effort.
            let allowed = |effort: &str| listed(effort).unwrap_or(true);
            if let Some(effort) =
                preferred_effort.filter(|effort| effort.as_deref().is_none_or(allowed))
            {
                selected.reasoning.effort.clone_from(effort);
            }
            if let Some(effort) = &selected.reasoning.effort {
                ensure!(
                    allowed(effort),
                    "unsupported configured reasoning effort {effort:?}"
                );
            }
        }
    }
    if preferred_effort.is_some() && selected.reasoning.effort.as_deref() == Some("none") {
        selected.reasoning.summary = false;
        selected.reasoning.budget_tokens = None;
    }
    if let Some(capabilities) = registry.model_capabilities(&selected.model)?
        && !capabilities.supports_reasoning_config
        && selected.reasoning.is_enabled()
    {
        // A later session edit (or a same-provider picker default) can save an
        // effort even when RequestShaper omits it. Keep that preference on
        // restore only. Never admit an unknown level, summary or token budget.
        let known_preference = matches!(admission, Admission::Restore)
            && !selected.reasoning.summary
            && selected.reasoning.budget_tokens.is_none()
            && selected.reasoning.effort.as_ref().is_some_and(|effort| {
                // A fresh catalogue has already checked the exact model and level.
                catalog.is_some()
                    || listed(effort).unwrap_or_else(|| {
                        profiles().any(|profile| profile.reasoning.effort.as_ref() == Some(effort))
                    })
            });
        ensure!(
            known_preference,
            "selected model does not support reasoning configuration"
        );
    }
    Ok(selected)
}

impl AppServerHandle {
    /// Exact transient selection for delegated work. Publication and its
    /// session-only metadata have an owner even if the caller disconnects.
    pub async fn apply_model_configuration(
        &self,
        model: ModelRef,
        reasoning: ReasoningConfig,
        stream: bool,
    ) -> Result<()> {
        let server = self.clone();
        tokio::spawn(async move {
            let baseline = server.authored_profile().await;
            let selected = Configuration {
                binding: binding(&baseline, &model)?,
                model,
                reasoning,
                stream,
                interactive: false,
            };
            apply(&server, &baseline, &selected, true, Admission::Exact).await
        })
        .await
        .context("session model configuration task failed")?
    }
}

/// The picker sends the full model reference so identical IDs can coexist
/// across providers. Keep same-provider changes on the ordinary settings path.
pub(super) async fn select(server: &AppServerHandle, model: ModelRef) -> Result<()> {
    if server
        .runtime
        .model_ref()
        .await
        .is_some_and(|active| active.provider == model.provider)
    {
        return server
            .update_selection(super::session_selection::SelectionUpdate::Model {
                model: model.model,
                scope: crate::core::ModelNameScope::Picker(model.provider),
            })
            .await;
    }

    let server = server.clone();
    tokio::spawn(async move {
        let baseline = server.authored_profile().await;
        let mut profiles = baseline
            .providers
            .values()
            .filter(|profile| profile.provider == model.provider);
        let first = profiles.next();
        let exact = first
            .into_iter()
            .chain(profiles)
            .find(|profile| profile.model == model.model);
        let selected = Configuration {
            binding: binding(&baseline, &model)?,
            reasoning: exact
                .map(|profile| profile.reasoning.clone())
                .unwrap_or_default(),
            stream: exact
                .or(first)
                .map_or_else(|| ProviderProfileConfig::default().stream, |p| p.stream),
            model,
            interactive: true,
        };
        apply(&server, &baseline, &selected, true, Admission::Picker).await
    })
    .await
    .context("session model selection task failed")?
}

async fn apply(
    server: &AppServerHandle,
    baseline: &Arc<AppConfig>,
    selected: &Configuration,
    write: bool,
    admission: Admission,
) -> Result<()> {
    let runs = server.runs.lock().await;
    runs.ensure_idle_for_model_configuration()?;
    let lock = server
        .config_path
        .as_deref()
        .map(super::config_builder::path_lock)
        .transpose()?;
    let _guard = match lock {
        Some(lock) => Some(lock.lock_owned().await),
        None => None,
    };
    {
        let current = server.authored_profile().await;
        // A selection retains the published, immutable profile. Only a
        // republish can require the content comparison; equal republishes
        // still permit the selection as before.
        ensure!(
            Arc::ptr_eq(&current, baseline)
                || serde_json::to_value(current.as_ref())?
                    == serde_json::to_value(baseline.as_ref())?,
            "profile changed during model configuration; retry selection"
        );
    }
    let mut transition = server.settings_transition.lock().await;
    let crate::core::RuntimeExecutionState {
        model_ref: current,
        reasoning,
        behavior,
        ..
    } = server.runtime.configuration_view().await;
    let (previous, preferred_effort) = if matches!(admission, Admission::Picker) {
        let previous = current
            .filter(|model| model != &selected.model)
            .map(|model| (model, reasoning.effort));
        let preferred = super::session_selection::profile_effort(
            baseline,
            server.config_path.as_deref(),
            &selected.model,
        )
        .await?
        .or_else(|| transition.get(&selected.model).cloned());
        (previous, preferred)
    } else {
        (None, None)
    };
    let preferred_effort = preferred_effort.as_ref();
    if server
        .runtime
        .apply_bound_model_configuration(&selected.model, selected.stream, |snapshot| async move {
            let selected = validate(
                &snapshot.registry,
                baseline,
                selected,
                admission,
                preferred_effort,
            )
            .await?;
            if write {
                persist_choice(server, baseline, &selected, false).await?;
            }
            Ok(selected.reasoning)
        })
        .await?
    {
        if let Some((model, effort)) = previous {
            transition.remember(model, effort);
        }
        return Ok(());
    }
    let behavior = super::session_behavior::resolved(behavior, baseline);
    let (assembly, selected) = prepare_with_admission(
        server,
        baseline,
        || super::session_behavior::overlay(baseline, &behavior),
        selected,
        admission,
        preferred_effort,
    )
    .await?;
    let snapshot = assembly.session_config_snapshot(
        server.permission_mode().await,
        server.runtime.approval_available(),
    );
    let model = selected.model.clone();
    let reasoning = selected.reasoning.clone();
    let report = server
        .runtime
        .reload_assembly_with_commit(
            assembly.with_authored_config(baseline),
            Some(snapshot),
            Some(model),
            None,
            Some(reasoning),
            || async {
                if write {
                    persist_choice(server, baseline, &selected, false).await?;
                }
                Ok(())
            },
        )
        .await?;
    if let Some((model, effort)) = previous {
        transition.remember(model, effort);
    }
    server.emit_modules_reloaded(report);
    Ok(())
}

pub(super) async fn restore(
    server: &AppServerHandle,
    fresh: bool,
    inherited: Option<Configuration>,
) -> Result<()> {
    let Some(store) = server.runtime.session_store() else {
        return Ok(());
    };
    let saved = if fresh {
        inherited.map(|selected| (selected, None))
    } else {
        super::session_selection::read_session_with_etag(store, FILE)
            .await?
            .map(|(selected, etag)| (selected, Some(etag)))
    };
    let Some((selected, etag)) = saved else {
        return Ok(());
    };
    let baseline = server.authored_profile().await;
    if selected.binding != binding(&baseline, &selected.model)?
        || !has_route(&baseline, &selected.model.provider)
    {
        return Ok(());
    }
    let model = &selected.model;
    let admission = if fresh {
        Admission::Inherit
    } else {
        Admission::Restore
    };
    let Err(error) = apply(server, &baseline, &selected, false, admission).await else {
        if fresh {
            persist(server, &selected).await?;
        }
        return Ok(());
    };
    if fresh {
        eprintln!("warning: could not restore the profile's last model in a new chat: {error:#}");
        return Ok(());
    }
    if !error.is::<ModelAbsentFromCatalog>() {
        let rejected_description =
            error
                .downcast_ref::<ProcessInvocationError>()
                .is_some_and(|failure| {
                    failure.module_id() == model.provider
                        && failure.method() == PROCESS_MODEL_DESCRIBE_METHOD
                        && matches!(failure.failure(), ProcessInvocationFailure::Module(_))
                });
        if !rejected_description {
            return Err(error);
        }
        // A provider may reject describe before admission reaches the catalog.
        // Probe the configured export without binding the missing model.
        let runtime = server.runtime.snapshot().await;
        let catalog = runtime
            .registry
            .refresh_inactive_model_catalog(&model.provider)
            .await;
        if !matches!(catalog, Ok(Some(catalog)) if !catalog.models.iter().any(|entry| entry.id == model.model))
        {
            return Err(error);
        }
    }
    // Keep the restored baseline and clear the obsolete choice before behavior
    // restore or profile reload can read it again.
    if let Some(etag) = etag {
        store
            .compare_exchange_metadata(FILE.to_owned(), Some(etag), None)
            .await?;
    }
    Ok(())
}

/// Human changes in a program-scoped child remain local to that session.
pub(super) async fn persist_if_scoped(
    server: &AppServerHandle,
    effective: &AppConfig,
    model: &ModelRef,
    reasoning: &ReasoningConfig,
    remember_effort: bool,
) -> Result<bool> {
    let baseline = server.authored_profile().await;
    // An explicit edit of the fallback must supersede a dormant selection,
    // not leave it in a second file to shadow the edit on the next resume.
    if let Stored::Current(previous) | Stored::Disabled(previous) =
        stored(server, &baseline).await?
    {
        persist_choice(
            server,
            &baseline,
            &Configuration {
                binding: binding(&baseline, model)?,
                model: model.clone(),
                reasoning: reasoning.clone(),
                stream: effective.active_model_config()?.stream,
                interactive: previous.interactive,
            },
            remember_effort,
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
