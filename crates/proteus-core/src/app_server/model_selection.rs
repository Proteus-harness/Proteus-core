pub(super) use proteus_contracts::app_protocol::config::ModelOption;

use futures_util::{StreamExt, stream};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::{Instant, timeout_at};

use crate::{
    contracts::ModelCatalog,
    core::{AppConfig, RuntimeRegistry},
    domain::{ModelRef, ReasoningConfig},
};

pub(super) struct SelectionSummary {
    pub models: Vec<ModelOption>,
    pub efforts: Vec<String>,
    pub error: Option<String>,
}

pub(super) struct ModelSelection {
    pub active: Option<ModelRef>,
    pub reasoning: ReasoningConfig,
    pub summary: SelectionSummary,
}

const INACTIVE_CATALOG_LIMIT: Duration = Duration::from_secs(6);
const INACTIVE_CATALOG_CONCURRENCY: usize = 4;

impl super::AppServerHandle {
    pub(super) async fn model_selection(&self) -> ModelSelection {
        let active = self.runtime.model_ref().await;
        let reasoning = self.runtime.reasoning().await;
        let config = self.config.read().await.clone();
        let summary = selection_summary(
            &config,
            &active,
            &reasoning,
            self.runtime.model_catalog().await,
        );
        ModelSelection {
            active,
            reasoning,
            summary,
        }
    }
}

fn discovered_options(provider: &str, catalog: ModelCatalog) -> impl Iterator<Item = ModelOption> {
    catalog.models.into_iter().map(move |model| ModelOption {
        provider: provider.to_owned(),
        name: model.id,
        label: model.display_name,
        description: model.description,
        hidden: model.hidden,
        reasoning_efforts: model.reasoning_efforts,
        default_reasoning_effort: model.default_reasoning_effort,
    })
}

fn configured_option(model: ModelRef) -> ModelOption {
    ModelOption {
        label: model.model.clone(),
        provider: model.provider,
        name: model.model,
        ..Default::default()
    }
}

fn group_configured_options(
    models: impl IntoIterator<Item = ModelRef>,
) -> BTreeMap<String, Vec<ModelOption>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for model in models {
        groups
            .entry(model.provider.clone())
            .or_default()
            .push(configured_option(model));
    }
    groups
}

pub(super) fn local_model_options(
    config: &AppConfig,
    active: &Option<ModelRef>,
    reasoning: &ReasoningConfig,
) -> (SelectionSummary, Vec<ModelOption>) {
    let mut active_options = Vec::new();
    let inactive =
        group_configured_options(configured_model_options(config).into_iter().filter_map(
            |model| {
                if active
                    .as_ref()
                    .is_some_and(|active| active.provider == model.provider)
                {
                    active_options.push(model);
                    None
                } else {
                    Some(model)
                }
            },
        ))
        .into_values()
        .flatten()
        .collect();
    let summary = match active {
        Some(active) => configured_selection(config, active, reasoning, active_options),
        None => SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: None,
        },
    };
    (summary, inactive)
}

/// Catalogs are grouped by the configured model route, not by model names:
/// different providers may offer the same model ID. Keep provider order stable
/// even when their independent metadata calls complete in a different order.
pub(super) async fn inactive_model_options(
    config: &AppConfig,
    active: Option<&ModelRef>,
    registry: &RuntimeRegistry,
) -> Vec<ModelOption> {
    let groups = group_configured_options(
        configured_model_options(config)
            .into_iter()
            .filter(|model| !active.is_some_and(|active| active.provider == model.provider)),
    );
    let deadline = Instant::now() + INACTIVE_CATALOG_LIMIT;
    stream::iter(groups.into_iter().map(|(provider, configured)| async move {
        if Instant::now() >= deadline {
            return Vec::new();
        }
        match timeout_at(deadline, registry.inactive_model_catalog(&provider)).await {
            Ok(Ok(Some(catalog))) => discovered_options(&provider, catalog).collect(),
            Ok(Ok(None)) => configured,
            _ => Vec::new(),
        }
    }))
    .buffered(INACTIVE_CATALOG_CONCURRENCY)
    .flat_map(stream::iter)
    .collect()
    .await
}

pub(super) fn selection_summary(
    config: &AppConfig,
    active: &Option<ModelRef>,
    reasoning: &ReasoningConfig,
    catalog: anyhow::Result<Option<ModelCatalog>>,
) -> SelectionSummary {
    let Some(active) = active else {
        return SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: None,
        };
    };
    match catalog {
        Ok(Some(catalog)) => SelectionSummary {
            efforts: catalog
                .models
                .iter()
                .find(|model| model.id == active.model)
                .map(|model| model.reasoning_efforts.clone())
                .unwrap_or_default(),
            models: discovered_options(&active.provider, catalog).collect(),
            error: None,
        },
        Ok(None) => {
            configured_selection(config, active, reasoning, configured_model_options(config))
        }
        Err(error) => SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: Some(format!("{error:#}")),
        },
    }
}

fn configured_model_options(config: &AppConfig) -> Vec<ModelRef> {
    let mut options = Vec::new();
    if let Ok(Some(model)) = config.selected_provider_profile() {
        options.push(ModelRef::new(&model.provider, &model.model));
    }
    for profile in config.providers.values() {
        if !options
            .iter()
            .any(|item| item.provider == profile.provider && item.model == profile.model)
        {
            options.push(ModelRef::new(&profile.provider, &profile.model));
        }
    }
    options
}

fn configured_reasoning_effort_options(
    config: &AppConfig,
    active_model: &ModelRef,
    reasoning: &ReasoningConfig,
) -> Vec<String> {
    let active_id = config.active_provider.as_deref();
    let selected = active_id.and_then(|id| config.providers.get(id));
    let matching = config.providers.iter().filter_map(|(id, profile)| {
        (Some(id.as_str()) != active_id
            && profile.provider == active_model.provider
            && profile.model == active_model.model)
            .then_some(profile)
    });

    let mut options = Vec::new();
    let mut push_unique = |value: &str| {
        let value = value.trim();
        if !value.is_empty() && !options.iter().any(|item| item == value) {
            options.push(value.to_owned());
        }
    };
    // The selected alias has priority even when the session currently
    // uses a different model. Never visit the same configured alias twice.
    for profile in selected.into_iter().chain(matching) {
        for effort in &profile.reasoning_efforts {
            push_unique(effort);
        }
        if let Some(effort) = profile.reasoning.effort.as_deref() {
            push_unique(effort);
        }
    }
    if let Some(effort) = reasoning.effort.as_deref() {
        push_unique(effort);
    }
    options
}

fn configured_selection(
    config: &AppConfig,
    active: &ModelRef,
    reasoning: &ReasoningConfig,
    mut configured: Vec<ModelRef>,
) -> SelectionSummary {
    let mut efforts = configured_reasoning_effort_options(config, active, reasoning);
    if !efforts.iter().any(|value| value == "none") {
        efforts.insert(0, "none".into());
    }
    if !configured.contains(active) {
        configured.insert(0, active.clone());
    }
    SelectionSummary {
        models: configured
            .into_iter()
            .filter(|model| model.provider == active.provider)
            .map(configured_option)
            .collect(),
        efforts,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_picker_prioritizes_selected_alias_without_duplicating_model() {
        let mut config: AppConfig = serde_json::from_value(serde_json::json!({
            "active_provider": "z",
            "providers": {
                "a": { "provider": "fake", "model": "first" },
                "b": { "provider": "fake", "model": "chosen" },
                "z": { "provider": "fake", "model": "chosen", "stream": false }
            }
        }))
        .unwrap();
        let first = ModelRef::new("fake", "first");
        let selected = ModelRef::new("fake", "chosen");
        assert_eq!(
            configured_model_options(&config),
            [selected.clone(), first.clone()]
        );
        assert!(!config.active_model_config().unwrap().stream);

        for alias in [None, Some(" "), Some("missing")] {
            config.active_provider = alias.map(str::to_owned);
            assert_eq!(
                configured_model_options(&config),
                [first.clone(), selected.clone()]
            );
        }
    }
}
