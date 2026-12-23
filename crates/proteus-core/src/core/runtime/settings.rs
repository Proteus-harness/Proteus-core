use super::execution::ExecutionAdmissionSnapshot;
use super::*;

enum EffortSource<'a> {
    Direct,
    ConditionalDefault(&'a ModelRef),
    Admitted {
        state: &'a RuntimeExecutionState,
        catalog: Option<&'a Arc<crate::contracts::ModelCatalog>>,
    },
}

fn same_effort_source(
    current: &ExecutionAdmissionSnapshot,
    expected: &RuntimeExecutionState,
) -> bool {
    // Conservatively refuse a replaced runtime, including a tools/profile reload.
    Arc::ptr_eq(&current.runtime, &expected.runtime)
        && current.model_ref == expected.model_ref
        && current.reasoning == expected.reasoning
}

impl AgentRuntime {
    pub(crate) async fn set_permission_mode_with_commit<F, Fut>(
        &self,
        mode: PermissionMode,
        commit: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<BehaviorSelection>>,
    {
        let _guard = self.services.reload_lock.lock().await;
        let behavior = commit().await?;
        let mut state = self.services.execution_state.write().await;
        state.permission_mode = mode;
        state.behavior = behavior;
        Ok(())
    }

    /// A bound provider can select another model without rebuilding its worker.
    /// Stream mode belongs to its construction, so that change uses reassembly.
    /// Validation, metadata commit and publication share the settings lock.
    pub(crate) async fn apply_bound_model_configuration<F, Fut>(
        &self,
        model: &ModelRef,
        stream: bool,
        commit: F,
    ) -> Result<bool>
    where
        F: FnOnce(Arc<super::RuntimeSnapshot>) -> Fut,
        Fut: std::future::Future<Output = Result<ReasoningConfig>>,
    {
        let _guard = self.services.reload_lock.lock().await;
        let state = self.capture_execution_snapshot(None).await;
        if !state
            .runtime
            .registry
            .model_config
            .as_ref()
            .is_some_and(|config| config.provider == model.provider && config.stream == stream)
        {
            return Ok(false);
        }
        let tools = state.runtime.registry.tools_for_model(Some(model))?;
        let reasoning = commit(state.runtime).await?;
        let mut state = self.services.execution_state.write().await;
        state.model_ref = Some(model.clone());
        state.reasoning = reasoning.clone();
        let registry = state.registry_mut();
        registry.tools = tools;
        registry.model_config = Some(crate::core::ModelConfig {
            provider: model.provider.clone(),
            model: model.model.clone(),
            stream,
            reasoning,
        });
        Ok(true)
    }

    pub(crate) async fn configuration_view(&self) -> RuntimeExecutionState {
        self.services.execution_state.read().await.clone()
    }

    pub async fn model_quota(&self) -> Result<Option<crate::contracts::ModelQuotaSnapshot>> {
        self.model_quota_with_retirement()
            .await
            .map(|(quota, _)| quota)
    }

    pub(crate) async fn model_quota_with_retirement(
        &self,
    ) -> Result<(Option<crate::contracts::ModelQuotaSnapshot>, bool)> {
        let (epoch, quota) = {
            let snapshot = self.snapshot().await;
            (snapshot.epoch, snapshot.registry.model_quota())
        };
        let quota = quota.await?;
        anyhow::ensure!(
            self.module_epoch().await == epoch,
            "model provider changed during quota lookup; retry lookup"
        );
        Ok(quota)
    }

    pub async fn model_catalog(&self) -> Result<Option<crate::contracts::ModelCatalog>> {
        Ok(self
            .snapshot()
            .await
            .registry
            .model_catalog()
            .await?
            .map(Arc::unwrap_or_clone))
    }

    pub async fn set_model_name(&self, model: String) -> Result<()> {
        self.set_model_name_with_commit(model, ModelNameScope::Direct, None, |_, _, _| async {
            Ok(())
        })
        .await
    }

    pub(crate) async fn set_model_name_with_commit<F, Fut>(
        &self,
        model: String,
        scope: ModelNameScope,
        preferred_effort: Option<&Option<String>>,
        commit: F,
    ) -> Result<()>
    where
        F: FnOnce(Arc<AppConfig>, ModelRef, ReasoningConfig) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let _guard = self.services.reload_lock.lock().await;
        let model = model.trim();
        anyhow::ensure!(!model.is_empty(), "model name must not be empty");
        let admission = self.capture_execution_snapshot(None).await;
        let snapshot = admission.runtime;
        let mut model_ref = admission
            .model_ref
            .ok_or_else(|| anyhow::anyhow!("no active model is configured"))?;
        let picker = matches!(scope, ModelNameScope::Picker(_));
        if let ModelNameScope::Picker(provider) | ModelNameScope::Discovered(provider) = scope {
            anyhow::ensure!(
                provider == model_ref.provider,
                "model provider changed during selection; retry selection"
            );
        }
        let current = model_ref.model == model;
        let config = snapshot.assembly_plan.config();
        let configured = config
            .providers
            .values()
            .find(|profile| profile.provider == model_ref.provider && profile.model == model);
        // A cache hit must be selectable by the same rule as a refreshed row.
        let matches_selection = |entry: &crate::contracts::ModelCatalogEntry| {
            entry.id == model && (!picker || !entry.hidden || current)
        };
        let catalog = snapshot
            .registry
            .model_catalog_for_choice(&model_ref.provider, configured.is_some(), |catalog| {
                catalog.models.iter().any(matches_selection)
            })
            .await?;
        if picker && catalog.is_none() {
            anyhow::ensure!(
                current || configured.is_some(),
                "model {model:?} is absent from the configured provider models"
            );
        }
        let selected = catalog
            .as_ref()
            .map(|catalog| {
                catalog
                    .models
                    .iter()
                    .find(|entry| matches_selection(entry))
                    .ok_or_else(|| {
                        anyhow::anyhow!("model {model:?} is absent from the provider catalog")
                    })
            })
            .transpose()?;
        model_ref.model = model.to_owned();
        let tools = snapshot.registry.tools_for_model(Some(&model_ref))?;
        let mut reasoning = admission.reasoning;
        if !current {
            if let Some(profile) = configured.filter(|_| selected.is_none() || picker) {
                reasoning = profile.reasoning.clone();
            } else if picker {
                reasoning.effort = None;
            }
        }
        let preferred_effort = preferred_effort.filter(|effort| {
            effort.as_ref().is_none_or(|effort| match selected {
                Some(option) => option.reasoning_efforts.contains(effort),
                None => configured.is_none_or(|profile| {
                    profile.reasoning_efforts.is_empty()
                        || profile.reasoning_efforts.contains(effort)
                }),
            })
        });
        if let Some(effort) = preferred_effort {
            reasoning.effort.clone_from(effort);
        }
        if let Some(selected) = selected {
            if reasoning
                .effort
                .as_ref()
                .map_or(preferred_effort.is_none(), |effort| {
                    !selected.reasoning_efforts.contains(effort)
                })
            {
                reasoning.effort = selected.default_reasoning_effort.clone();
            }
            if reasoning.effort.as_deref() == Some("none") || selected.reasoning_efforts.is_empty()
            {
                reasoning.summary = false;
                reasoning.budget_tokens = None;
            }
        }
        drop(catalog);
        commit(
            snapshot.assembly_plan.shared_config(),
            model_ref.clone(),
            reasoning.clone(),
        )
        .await?;
        let mut state = self.services.execution_state.write().await;
        drop(snapshot);
        state.model_ref = Some(model_ref);
        state.registry_mut().tools = tools;
        state.reasoning = reasoning;
        Ok(())
    }

    /// Полная замена provider+model, например после смены `active_provider`
    /// через config builder: `reload_assembly` пересобирает model adapter, но
    /// не трогает runtime override model_ref.
    pub async fn set_model_ref(&self, model_ref: ModelRef) -> Result<()> {
        let _guard = self.services.reload_lock.lock().await;
        let snapshot = self.snapshot().await;
        let tools = snapshot.registry.tools_for_model(Some(&model_ref))?;
        let mut state = self.services.execution_state.write().await;
        anyhow::ensure!(
            state.runtime.epoch == snapshot.epoch,
            "model provider changed during selection; retry selection"
        );
        drop(snapshot);
        state.model_ref = Some(model_ref);
        state.registry_mut().tools = tools;
        Ok(())
    }

    pub async fn model_ref(&self) -> Option<ModelRef> {
        self.services.execution_state.read().await.model_ref.clone()
    }

    pub async fn set_reasoning_enabled(&self, enabled: bool) {
        // This no-I/O wrapper cannot fail for a configured runtime.
        self.set_reasoning_enabled_with_commit(enabled, |_, _, _| async { Ok(()) })
            .await
            .expect("in-memory reasoning update");
    }

    pub(crate) async fn set_reasoning_enabled_with_commit<F, Fut>(
        &self,
        enabled: bool,
        commit: F,
    ) -> Result<()>
    where
        F: FnOnce(Arc<AppConfig>, ModelRef, ReasoningConfig) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let _guard = self.services.reload_lock.lock().await;
        let state = self.services.execution_state.read().await;
        let default_reasoning = state.configured_reasoning();
        let mut reasoning = state.reasoning.clone();
        if enabled {
            if reasoning.effort.is_none() || reasoning.effort.as_deref() == Some("none") {
                reasoning.effort = default_reasoning.effort;
            }
            reasoning.summary = default_reasoning.summary;
            reasoning.budget_tokens = default_reasoning.budget_tokens;
        } else {
            reasoning.effort = None;
            reasoning.summary = false;
            reasoning.budget_tokens = None;
        }
        let model = state.model_ref.clone();
        let config = state.runtime.assembly_plan.shared_config();
        drop(state);
        if let Some(model) = model {
            commit(config, model, reasoning.clone()).await?;
        }
        self.services.execution_state.write().await.reasoning = reasoning;
        Ok(())
    }

    pub async fn set_reasoning_effort(&self, effort: Option<String>) -> Result<()> {
        self.set_reasoning_effort_with_commit(effort, |_, _, _| async { Ok(()) })
            .await
    }

    pub(crate) async fn set_reasoning_effort_with_commit<F, Fut>(
        &self,
        effort: Option<String>,
        commit: F,
    ) -> Result<()>
    where
        F: FnOnce(Arc<AppConfig>, ModelRef, ReasoningConfig) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        self.apply_reasoning_effort(effort, EffortSource::Direct, commit)
            .await
    }

    /// Commit an explicit session choice only in the state its catalog admitted.
    pub(crate) async fn set_admitted_reasoning_effort_with_commit<F, Fut>(
        &self,
        effort: String,
        admitted: &RuntimeExecutionState,
        catalog: Option<&Arc<crate::contracts::ModelCatalog>>,
        commit: F,
    ) -> Result<()>
    where
        F: FnOnce(Arc<AppConfig>, ModelRef, ReasoningConfig) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        self.apply_reasoning_effort(
            Some(effort),
            EffortSource::Admitted {
                state: admitted,
                catalog,
            },
            commit,
        )
        .await
    }

    /// A client-supplied fallback is scoped to this model and runtime.
    pub(crate) async fn set_default_reasoning_effort(
        &self,
        model: &ModelRef,
        effort: String,
    ) -> Result<()> {
        self.apply_reasoning_effort(
            Some(effort),
            EffortSource::ConditionalDefault(model),
            |_, _, _| async { Ok(()) },
        )
        .await
    }

    async fn apply_reasoning_effort<F, Fut>(
        &self,
        effort: Option<String>,
        source: EffortSource<'_>,
        commit: F,
    ) -> Result<()>
    where
        F: FnOnce(Arc<AppConfig>, ModelRef, ReasoningConfig) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let _guard = self.services.reload_lock.lock().await;
        let admission = self.capture_execution_snapshot(None).await;
        if let EffortSource::ConditionalDefault(model) = source
            && (admission.model_ref.as_ref() != Some(model) || admission.reasoning.effort.is_some())
        {
            return Ok(());
        }
        if let EffortSource::Admitted {
            state: expected, ..
        } = source
        {
            anyhow::ensure!(
                same_effort_source(&admission, expected),
                "model or reasoning settings changed during selection; retry selection"
            );
        }
        let snapshot = admission.runtime;
        let catalog = match (admission.model_ref.as_ref(), effort.as_deref(), &source) {
            (Some(active), Some(effort), EffortSource::ConditionalDefault(_)) => {
                let Some(catalog) = snapshot
                    .registry
                    .last_shared_model_catalog(&active.provider)
                else {
                    return Ok(());
                };
                if !catalog.models.iter().any(|entry| {
                    entry.id == active.model
                        && entry.default_reasoning_effort.is_none()
                        && entry
                            .reasoning_efforts
                            .iter()
                            .any(|option| option == effort)
                }) {
                    return Ok(());
                }
                Some(catalog)
            }
            (
                Some(active),
                Some(_),
                EffortSource::Admitted {
                    catalog: Some(expected),
                    ..
                },
            ) if snapshot
                .registry
                .choice_catalog_is_current(&active.provider, expected) =>
            {
                // Same runtime overlay and the same raw cache record admitted the exact choice.
                None
            }
            (Some(active), Some(effort), EffortSource::Direct | EffortSource::Admitted { .. }) => {
                snapshot
                    .registry
                    .model_catalog_for_choice(&active.provider, false, |catalog| {
                        catalog.models.iter().any(|entry| {
                            entry.id == active.model
                                && entry
                                    .reasoning_efforts
                                    .iter()
                                    .any(|choice| choice == effort)
                        })
                    })
                    .await?
            }
            _ => None,
        };
        let state = self.services.execution_state.read().await;
        anyhow::ensure!(
            state.runtime.epoch == snapshot.epoch,
            "model provider changed during catalog lookup; retry selection"
        );
        if let (Some(catalog), Some(effort)) = (&catalog, &effort) {
            let model = catalog
                .models
                .iter()
                .find(|entry| {
                    Some(entry.id.as_str()) == state.model_ref.as_ref().map(|m| m.model.as_str())
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("active model is absent from the provider catalog")
                })?;
            anyhow::ensure!(
                model.reasoning_efforts.contains(effort),
                "unsupported reasoning effort {effort:?} for {}",
                model.id
            );
        }
        drop(catalog);
        let default_reasoning = state.configured_reasoning();
        let mut reasoning = state.reasoning.clone();
        match effort.as_deref() {
            // «none» — первоклассное значение effort: выключает рассуждения
            // целиком. Веб-клиент шлёт его вместо пары /reasoning + /effort.
            Some("none") => {
                reasoning.effort = Some("none".to_owned());
                reasoning.summary = false;
                reasoning.budget_tokens = None;
            }
            // Конкретный effort включает рассуждения, даже если они были
            // выключены: summary/budget возвращаются к дефолтам конфига.
            Some(value) => {
                if !reasoning.is_enabled() {
                    reasoning.summary = default_reasoning.summary;
                    reasoning.budget_tokens = default_reasoning.budget_tokens;
                }
                reasoning.effort = Some(value.to_owned());
            }
            // null — «auto»: явного effort нет, остальное не трогаем.
            None => reasoning.effort = None,
        }
        let model = state.model_ref.clone();
        let config = (!matches!(source, EffortSource::ConditionalDefault(_)))
            .then(|| state.runtime.assembly_plan.shared_config());
        drop(state);
        if let (Some(config), Some(model)) = (config, model) {
            commit(config, model, reasoning.clone()).await?;
        }
        self.services.execution_state.write().await.reasoning = reasoning;
        Ok(())
    }

    /// Restore a previously validated user choice before exposing the runtime.
    /// No catalog request is required: a temporary discovery outage must not
    /// replace a durable selection with the configured default.
    pub(crate) async fn restore_model_selection(
        &self,
        model: ModelRef,
        reasoning: ReasoningConfig,
    ) -> Result<()> {
        let _guard = self.services.reload_lock.lock().await;
        let snapshot = self.snapshot().await;
        let configured = snapshot
            .registry
            .model_config
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("saved selection has no active model provider"))?;
        anyhow::ensure!(
            configured.provider == model.provider,
            "saved model provider does not match active provider"
        );
        let tools = snapshot.registry.tools_for_model(Some(&model))?;
        let mut state = self.services.execution_state.write().await;
        drop(snapshot);
        state.model_ref = Some(model);
        state.reasoning = reasoning;
        state.registry_mut().tools = tools;
        Ok(())
    }

    pub async fn reasoning(&self) -> ReasoningConfig {
        self.services.execution_state.read().await.reasoning.clone()
    }
}

impl RuntimeExecutionState {
    // A running turn keeps the registry originally admitted for it, even if
    // another caller changes the selected model or reloads tools.
    pub(super) fn registry_mut(&mut self) -> &mut RuntimeRegistry {
        &mut Arc::make_mut(&mut self.runtime).registry
    }

    fn configured_reasoning(&self) -> ReasoningConfig {
        // Defaults belong to the published assembly, not the runtime's first
        // provider. Reading them under execution_state preserves reload rollback.
        self.runtime
            .registry
            .model_config
            .as_ref()
            .map(|config| config.reasoning.clone())
            .unwrap_or_default()
    }
}
