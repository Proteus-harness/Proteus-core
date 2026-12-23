//! Small user preferences, separate from canonical history and shared profiles.
use std::{
    collections::VecDeque,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    core::{AgentRuntime, AppConfig, config_store_root},
    digest_hex::json_sha256_hex,
    domain::{ModelRef, ReasoningConfig},
};

const FILE: &str = "model-selection.json";
/// Shared budget for session preference readers and writers. Count compact JSON bytes.
pub(super) const MAX_BYTES: u64 = 16 * 1024;

/// The session remembers the effort of models it has switched away from.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct ModelEfforts(VecDeque<(ModelRef, Option<String>)>);

impl ModelEfforts {
    pub(super) fn get(&self, model: &ModelRef) -> Option<&Option<String>> {
        self.0
            .iter()
            .find(|(key, _)| key == model)
            .map(|(_, effort)| effort)
    }

    pub(super) fn remember(&mut self, model: ModelRef, effort: Option<String>) {
        const MAX_MODELS: usize = 64;
        self.0.retain(|(key, _)| key != &model);
        while self.0.len() >= MAX_MODELS {
            self.0.pop_front();
        }
        self.0.push_back((model, effort));
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    version: u32,
    binding: String,
    model: ModelRef,
    reasoning: ReasoningConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<ProfilePreferences>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfilePreferences {
    efforts: ModelEfforts,
    scoped: Option<ProfileRoute>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileRoute {
    binding: String,
    stream: bool,
}

impl Selection {
    fn for_binding(self, expected: &str) -> Result<Option<Self>> {
        ensure!(
            self.version == 1,
            "unsupported selection version {}",
            self.version
        );
        ensure!(!self.model.model.trim().is_empty(), "saved model is empty");
        Ok((self.binding == expected).then_some(self))
    }
}

pub(super) fn resolved_path(path: &Path) -> Result<PathBuf> {
    let selection = crate::core::config_selection(path)?;
    let resolved = super::path_utils::config_file_identity(path)?
        .context("cannot resolve selection profile path")?;
    crate::core::with_config_selection(resolved, selection)
}

fn binding(config: &AppConfig, path: &Path) -> Result<Option<String>> {
    Ok(binding_with_provider(config, path)?.map(|(binding, _)| binding))
}

fn binding_with_provider(config: &AppConfig, path: &Path) -> Result<Option<(String, String)>> {
    let Some(model) = config.selected_model_config()? else {
        return Ok(None);
    };
    // Hash route configuration rather than storing credentials or guessing
    // provider-owned endpoint keys. An explicitly changed profile baseline or
    // adapter/route invalidates an older choice instead of undoing a reload.
    let (route, components) = config.model_route_identity(&model.provider);
    let binding = json_sha256_hex(&(
        resolved_path(path)?,
        &config.profile.name,
        &config.active_provider,
        &model,
        route,
        components,
    ))?;
    Ok(Some((binding, model.provider)))
}

/// Hot publication follows the same invalidation as cold preference restore.
/// Delegated session configurations have a separate binding and policy.
pub(super) fn binding_changed(previous: &AppConfig, next: &AppConfig, path: &Path) -> Result<bool> {
    Ok(binding(previous, path)? != binding(next, path)?)
}

fn last_path(config: &AppConfig, path: &Path) -> Result<PathBuf> {
    // Exactly one value file per profile/provider alias. Route revisions affect
    // the binding stored inside, never create a growing file for each edit.
    profile_preference_path(
        &config.profile.name,
        path,
        "model-selections",
        config.active_provider.as_deref(),
    )
}

pub(super) fn profile_preference_path(
    profile_name: &str,
    path: &Path,
    directory: &str,
    provider_alias: Option<&str>,
) -> Result<PathBuf> {
    let key = json_sha256_hex(&(resolved_path(path)?, profile_name, provider_alias))?;
    Ok(config_store_root(path)
        .join(directory)
        .join(format!("{key}.json")))
}

pub(super) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read selection {}", path.display()));
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "selection file exceeds {MAX_BYTES} bytes: {}",
        path.display()
    );
    Ok(Some(bytes))
}

pub(super) async fn read_session<T: serde::de::DeserializeOwned>(
    store: &crate::core::SessionStore,
    key: &str,
) -> Result<Option<T>> {
    Ok(read_session_with_etag(store, key)
        .await?
        .map(|(value, _)| value))
}

pub(super) async fn read_session_with_etag<T: serde::de::DeserializeOwned>(
    store: &crate::core::SessionStore,
    key: &str,
) -> Result<Option<(T, String)>> {
    let Some(document) = store.read_metadata_document(key).await? else {
        return Ok(None);
    };
    // Session preferences retain their small application-level limit even if
    // the selected storage supports larger generic metadata documents.
    crate::json_size::bounded_encoded_len(
        &document.value,
        MAX_BYTES as usize,
        "selection exceeds its size limit",
    )?;
    Ok(Some((
        serde_json::from_value(document.value)?,
        document.etag,
    )))
}

fn read_selection(path: &Path, expected: &str) -> Result<Option<Selection>> {
    let Some(bytes) = read_bytes(path)? else {
        return Ok(None);
    };
    let selection: Selection = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid selection {}", path.display()))?;
    selection.for_binding(expected)
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("selection path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".selection-{}.tmp", crate::domain::new_call_id()));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        if let Ok(metadata) = std::fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.with_context(|| format!("persist selection {}", path.display()))
}

/// Write the session preference first. On ordinary publication failure,
/// restore its exact previous value only while our write still owns the etag.
/// The caller owns locking, cancellation and the second publication itself.
pub(super) async fn persist_then<Fut: Future<Output = Result<()>>>(
    store: &crate::core::SessionStore,
    key: &'static str,
    value: serde_json::Value,
    label: &'static str,
    publish: impl FnOnce() -> Fut,
) -> Result<()> {
    let previous = store.read_metadata_document(key).await?;
    let written = store
        .compare_exchange_metadata(
            key.to_owned(),
            previous.as_ref().map(|document| document.etag.clone()),
            Some(value),
        )
        .await?
        .with_context(|| format!("{label} write did not return a document"))?;
    if let Err(error) = publish().await {
        let rollback = store
            .compare_exchange_metadata(
                key.to_owned(),
                Some(written.etag),
                previous.map(|document| document.value),
            )
            .await;
        return match rollback {
            Ok(_) => Err(error),
            Err(rollback) => {
                Err(error.context(format!("{label} rollback also failed: {rollback:#}")))
            }
        };
    }
    Ok(())
}

fn update_profile(path: &Path, mut selection: Selection, remember_effort: bool) -> Result<()> {
    // Desktop can run several Core processes on the same profile. Hold the
    // file lock only for merging and publishing the small preference file.
    let locks = path
        .parent()
        .context("selection path has no parent")?
        .join(".locks");
    std::fs::create_dir_all(&locks)?;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(path.file_name().context("selection path has no filename")?))?;
    lock.lock()?;
    let prior = read_selection(path, &selection.binding)?;
    let mut preferences = selection.profile.take().unwrap_or_default();
    preferences.efforts = prior.map(saved_efforts).unwrap_or_default();
    if remember_effort {
        preferences
            .efforts
            .remember(selection.model.clone(), selection.reasoning.effort.clone());
    }
    selection.profile = Some(preferences);
    let mut bytes = serde_json::to_vec(&selection)?;
    if bytes.len() as u64 > MAX_BYTES {
        // Compact JSON arrays lose the encoded entry and, unless it was the
        // only entry, one comma. Encode each evicted entry just once rather
        // than encoding the entire selection once per eviction under the lock.
        let profile = selection.profile.as_mut().expect("profile initialized");
        let efforts = &mut profile.efforts.0;
        let mut size = bytes.len();
        while size as u64 > MAX_BYTES {
            let oldest = efforts
                .pop_front()
                .context("selection exceeds its size limit")?;
            size -=
                crate::json_size::exact_encoded_len(&oldest)? + usize::from(!efforts.is_empty());
        }
        bytes.clear();
        serde_json::to_writer(&mut bytes, &selection)?;
        ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "selection exceeds its size limit"
        );
    }
    atomic_write(path, &bytes)
}

fn saved_efforts(selection: Selection) -> ModelEfforts {
    if let Some(profile) = selection.profile {
        return profile.efforts;
    }
    let mut efforts = ModelEfforts::default();
    if selection.reasoning.effort.is_some() {
        efforts.remember(selection.model, selection.reasoning.effort);
    }
    efforts
}

pub(super) async fn profile_effort(
    config: &AppConfig,
    path: Option<&Path>,
    model: &ModelRef,
) -> Result<Option<Option<String>>> {
    let Some(path) = path else { return Ok(None) };
    let Some(binding) = binding(config, path)? else {
        return Ok(None);
    };
    let last = last_path(config, path)?;
    let model = model.clone();
    tokio::task::spawn_blocking(move || {
        Ok(read_selection(&last, &binding)?
            .and_then(|selection| saved_efforts(selection).get(&model).cloned()))
    })
    .await
    .context("saved model effort reader failed")?
}

pub(super) enum SelectionUpdate {
    Model {
        model: String,
        scope: crate::core::ModelNameScope,
    },
    ReasoningEnabled(bool),
    ReasoningEffort(Option<String>),
    AdmittedReasoningEffort {
        state: crate::core::RuntimeExecutionState,
        effort: String,
        catalog: Option<Arc<crate::contracts::ModelCatalog>>,
    },
    DefaultReasoningEffort {
        model: ModelRef,
        effort: String,
    },
}

impl super::AppServerHandle {
    /// Once admitted, persistence and runtime publication have one owner even
    /// when the request disconnects or its calling future is cancelled.
    pub(super) async fn update_selection(&self, update: SelectionUpdate) -> Result<()> {
        let server = self.clone();
        tokio::spawn(async move {
            let mut transition = server.settings_transition.lock().await;
            match update {
                SelectionUpdate::Model { model, scope } => {
                    let crate::core::RuntimeExecutionState {
                        model_ref: previous,
                        reasoning,
                        ..
                    } = server.runtime.configuration_view().await;
                    let target = previous
                        .as_ref()
                        .map(|previous| ModelRef::new(&previous.provider, model.trim()));
                    let preferred = if let Some(target) = target
                        .as_ref()
                        .filter(|target| Some(*target) != previous.as_ref())
                    {
                        let baseline = server.authored_profile().await;
                        profile_effort(&baseline, server.config_path.as_deref(), target)
                            .await?
                            .or_else(|| transition.get(target).cloned())
                    } else {
                        None
                    };
                    server
                        .runtime
                        .set_model_name_with_commit(
                            model,
                            scope,
                            preferred.as_ref(),
                            |config, model, reasoning| {
                                server.persist_selection(config, model, reasoning, false)
                            },
                        )
                        .await?;
                    if let Some(previous) =
                        previous.filter(|previous| Some(previous) != target.as_ref())
                    {
                        transition.remember(previous, reasoning.effort);
                    }
                    Ok(())
                }
                SelectionUpdate::ReasoningEnabled(enabled) => {
                    server
                        .runtime
                        .set_reasoning_enabled_with_commit(enabled, |config, model, reasoning| {
                            server.persist_selection(config, model, reasoning, true)
                        })
                        .await
                }
                SelectionUpdate::ReasoningEffort(effort) => {
                    server
                        .runtime
                        .set_reasoning_effort_with_commit(effort, |config, model, reasoning| {
                            server.persist_selection(config, model, reasoning, true)
                        })
                        .await
                }
                SelectionUpdate::AdmittedReasoningEffort {
                    state,
                    effort,
                    catalog,
                } => {
                    server
                        .runtime
                        .set_admitted_reasoning_effort_with_commit(
                            effort,
                            &state,
                            catalog.as_ref(),
                            |config, model, reasoning| {
                                server.persist_selection(config, model, reasoning, true)
                            },
                        )
                        .await
                }
                SelectionUpdate::DefaultReasoningEffort { model, effort } => {
                    server
                        .runtime
                        .set_default_reasoning_effort(&model, effort)
                        .await
                }
            }
        })
        .await
        .context("selection update task failed")?
    }

    pub(super) async fn persist_selection(
        &self,
        config: Arc<AppConfig>,
        model: ModelRef,
        reasoning: ReasoningConfig,
        remember_effort: bool,
    ) -> Result<()> {
        if super::session_model::persist_if_scoped(
            self,
            &config,
            &model,
            &reasoning,
            remember_effort,
        )
        .await?
        {
            return Ok(());
        }
        let Some(path) = &self.config_path else {
            return Ok(());
        };
        let (binding, provider) =
            binding_with_provider(&config, path)?.context("selection has no active provider")?;
        ensure!(
            model.provider == provider,
            "selection provider does not match published profile"
        );
        let selection = Selection {
            version: 1,
            binding,
            model,
            reasoning,
            profile: None,
        };
        let value = serde_json::to_value(&selection)?;
        self.persist_profile_choice(&config, selection, FILE, value, remember_effort)
            .await
    }

    async fn persist_profile_choice(
        &self,
        config: &AppConfig,
        selection: Selection,
        key: &'static str,
        value: serde_json::Value,
        remember_effort: bool,
    ) -> Result<()> {
        let (Some(path), Some(store)) = (&self.config_path, self.runtime.session_store()) else {
            return Ok(());
        };
        let last = last_path(config, path)?;
        let lock = super::config_builder::path_lock(&last)?;
        let guard = lock.lock_owned().await;
        let store = store.clone();
        tokio::spawn(async move {
            // The owner retains the global path lock through storage commit and rollback.
            let _guard = guard;
            #[cfg(test)]
            {
                let session = store.session_dir().join(FILE);
                tokio::task::spawn_blocking(move || tests::pause_persistence(&session)).await?;
            }
            persist_then(&store, key, value, "session selection", || async move {
                tokio::task::spawn_blocking(move || {
                    update_profile(&last, selection, remember_effort)
                })
                .await
                .context("last-used selection writer failed")?
            })
            .await
        })
        .await
        .context("selection persistence task failed")?
    }

    pub(super) async fn persist_scoped_profile_choice(
        &self,
        baseline: &AppConfig,
        selected: &super::session_model::Configuration,
        remember_effort: bool,
    ) -> Result<bool> {
        let Some(path) = &self.config_path else {
            return Ok(false);
        };
        let Some(binding) = binding(baseline, path)? else {
            return Ok(false);
        };
        self.persist_profile_choice(
            baseline,
            Selection {
                version: 1,
                binding,
                model: selected.model.clone(),
                reasoning: selected.reasoning.clone(),
                profile: Some(ProfilePreferences {
                    scoped: Some(ProfileRoute {
                        binding: selected.binding.clone(),
                        stream: selected.stream,
                    }),
                    ..Default::default()
                }),
            },
            super::session_model::FILE,
            serde_json::to_value(selected)?,
            remember_effort,
        )
        .await?;
        Ok(true)
    }
}

pub(super) async fn restore(
    runtime: &Arc<AgentRuntime>,
    config: &AppConfig,
    config_path: Option<&Path>,
    is_new: bool,
) -> Result<Option<super::session_model::Configuration>> {
    let (Some(path), Some(store)) = (config_path, runtime.session_store()) else {
        return Ok(None);
    };
    let Some((binding, provider)) = binding_with_provider(config, path)? else {
        return Ok(None);
    };
    let selected = if is_new {
        let source = last_path(config, path)?;
        tokio::task::spawn_blocking(move || read_selection(&source, &binding))
            .await
            .context("selection restore worker failed")??
    } else {
        let selected: Option<Selection> = read_session(store, FILE).await?;
        match selected {
            Some(selection) => selection.for_binding(&binding)?,
            None => None,
        }
    };
    if let Some(mut selection) = selected {
        if is_new && let Some(route) = selection.profile.take().and_then(|profile| profile.scoped) {
            return Ok(Some(super::session_model::Configuration {
                binding: route.binding,
                stream: route.stream,
                model: selection.model,
                reasoning: selection.reasoning,
                interactive: true,
            }));
        }
        ensure!(
            provider == selection.model.provider,
            "saved selection provider mismatch"
        );
        let (model, reasoning, inherited) = if is_new {
            // Only a new session still needs the snapshot for a durable write.
            (
                selection.model.clone(),
                selection.reasoning.clone(),
                Some(selection),
            )
        } else {
            (selection.model, selection.reasoning, None)
        };
        runtime.restore_model_selection(model, reasoning).await?;
        if let Some(inherited) = inherited {
            // Freeze the inherited choice for this session. Subsequent changes
            // in another chat must never override it on resume.
            store
                .write_metadata(FILE, serde_json::to_value(&inherited)?)
                .await?;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
