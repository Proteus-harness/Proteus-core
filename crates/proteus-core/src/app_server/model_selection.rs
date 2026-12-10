pub(super) use proteus_contracts::app_protocol::config::ModelOption;

use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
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

const INACTIVE_CATALOG_LIMIT: Duration = Duration::from_secs(6);
const INACTIVE_CATALOG_CONCURRENCY: usize = 4;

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

fn configured_option(provider: &str, model: &str) -> ModelOption {
    ModelOption {
        provider: provider.to_owned(),
        name: model.to_owned(),
        label: model.to_owned(),
        ..Default::default()
    }
}

pub(super) type ConfiguredModelGroups<'a> = BTreeMap<&'a str, Vec<&'a str>>;

fn group_configured_models<'a>(
    models: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> ConfiguredModelGroups<'a> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (provider, model) in models {
        groups.entry(provider).or_default().push(model);
    }
    groups
}

pub(super) fn local_model_options<'a>(
    config: &'a AppConfig,
    active: &'a Option<ModelRef>,
    reasoning: &'a ReasoningConfig,
) -> (
    impl FnOnce() -> SelectionSummary + 'a,
    ConfiguredModelGroups<'a>,
) {
    let mut groups = group_configured_models(configured_models(config));
    let active_group = active.as_ref().map(|active| {
        (
            active,
            groups.remove(active.provider.as_str()).unwrap_or_default(),
        )
    });
    // A cached or discovered catalog can replace these local model rows.
    let local = move || match active_group {
        Some((active, models)) => configured_selection(config, active, reasoning, models),
        None => SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: None,
        },
    };
    (local, groups)
}

/// Catalogs are grouped by the configured model route, not by model names:
/// different providers may offer the same model ID. Keep provider order stable
/// even when their independent metadata calls complete in a different order.
pub(super) async fn inactive_model_options(
    config: &AppConfig,
    active: Option<&ModelRef>,
    registry: &RuntimeRegistry,
) -> Vec<ModelOption> {
    let groups = configured_inactive_model_groups(config, active);
    let deadline = Instant::now() + INACTIVE_CATALOG_LIMIT;
    let lookup = |(provider, configured)| async move {
        if Instant::now() < deadline
            && let Ok(Ok(catalog)) = timeout_at(
                deadline,
                registry.interactive_inactive_model_catalog(provider),
            )
            .await
        {
            return (provider, configured, catalog);
        }
        (provider, configured, registry.last_model_catalog(provider))
    };
    // Refill a slot when *any* provider finishes. A slow provider must not
    // spend the shared deadline on behalf of untouched independent providers.
    let mut completed = Vec::with_capacity(groups.len());
    let mut groups = groups.into_iter();
    let mut lookups = FuturesUnordered::new();
    for group in groups.by_ref().take(INACTIVE_CATALOG_CONCURRENCY) {
        lookups.push(lookup(group));
    }
    while let Some(result) = lookups.next().await {
        completed.push(result);
        if let Some(group) = groups.next() {
            lookups.push(lookup(group));
        }
    }
    // Restore configured provider order, not the order of individual model rows.
    completed.sort_unstable_by_key(|(provider, _, _)| *provider);
    let mut options = Vec::new();
    for result in completed {
        match result {
            (provider, _, Some(catalog)) => {
                options.extend(discovered_options(provider, catalog));
            }
            (provider, configured, None) => options.extend(
                configured
                    .into_iter()
                    .map(|model| configured_option(provider, model)),
            ),
        }
    }
    options
}

pub(super) fn cached_inactive_model_options(
    groups: ConfiguredModelGroups<'_>,
    mut last_catalog: impl FnMut(&str) -> Option<ModelCatalog>,
) -> Vec<ModelOption> {
    let mut options = Vec::new();
    for (provider, models) in groups {
        match last_catalog(provider) {
            Some(catalog) => options.extend(discovered_options(provider, catalog)),
            None => options.extend(
                models
                    .into_iter()
                    .map(|model| configured_option(provider, model)),
            ),
        }
    }
    options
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
        Ok(None) => configured_selection(
            config,
            active,
            reasoning,
            configured_provider_models(config, &active.provider),
        ),
        Err(error) => SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: Some(format!("{error:#}")),
        },
    }
}

fn configured_model_candidates(config: &AppConfig) -> impl Iterator<Item = (&str, &str)> {
    // Match active_model_config's selected alias order without building an
    // owned model configuration (including its unused reasoning settings).
    let selected = config.selected_provider_profile().ok().flatten();
    selected
        .into_iter()
        .chain(config.providers.values())
        .map(|profile| (profile.provider.as_str(), profile.model.as_str()))
}

fn configured_models(config: &AppConfig) -> impl Iterator<Item = (&str, &str)> {
    distinct_configured_models(configured_model_candidates(config))
}

fn distinct_configured_models<'a>(
    models: impl Iterator<Item = (&'a str, &'a str)>,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    let mut seen = BTreeSet::new();
    models.filter(move |&model| seen.insert(model))
}

pub(super) fn configured_inactive_model_groups<'a>(
    config: &'a AppConfig,
    active: Option<&ModelRef>,
) -> ConfiguredModelGroups<'a> {
    // Exclude the active route before indexing duplicates or allocating a group.
    let inactive = configured_model_candidates(config)
        .filter(|(provider, _)| !active.is_some_and(|model| model.provider == *provider));
    group_configured_models(distinct_configured_models(inactive))
}

fn configured_provider_models<'a>(
    config: &'a AppConfig,
    selected_provider: &'a str,
) -> impl Iterator<Item = &'a str> {
    // The provider is fixed, so only its distinct model names need an index.
    let mut seen = BTreeSet::new();
    configured_model_candidates(config)
        .filter(move |(provider, _)| *provider == selected_provider)
        .map(|(_, model)| model)
        .filter(move |&model| seen.insert(model))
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

fn configured_selection<'a>(
    config: &AppConfig,
    active: &ModelRef,
    reasoning: &ReasoningConfig,
    configured: impl IntoIterator<Item = &'a str>,
) -> SelectionSummary {
    let mut efforts = configured_reasoning_effort_options(config, active, reasoning);
    if !efforts.iter().any(|value| value == "none") {
        efforts.insert(0, "none".into());
    }
    let mut models: Vec<_> = configured
        .into_iter()
        .map(|model| configured_option(&active.provider, model))
        .collect();
    if !models.iter().any(|model| model.name == active.model) {
        models.insert(0, configured_option(&active.provider, &active.model));
    }
    SelectionSummary {
        models,
        efforts,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_configured_groups_match_local_fallback_groups() {
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "active_provider": "z-selected",
            "providers": {
                "a-codex": {"provider": "codex", "model": "shared"},
                "b-open": {"provider": "open", "model": "alternate"},
                "c-alias": {"provider": "open", "model": "shared"},
                "d-fake": {"provider": "fake", "model": "local"},
                "z-selected": {"provider": "open", "model": "shared"}
            }
        }))
        .unwrap();
        let reasoning = ReasoningConfig::default();
        for provider in [None, Some("open"), Some("codex"), Some("external")] {
            let active = provider.map(|provider| ModelRef::new(provider, "live-only"));
            let (_, expected) = local_model_options(&config, &active, &reasoning);
            assert_eq!(
                configured_inactive_model_groups(&config, active.as_ref()),
                expected
            );
        }
    }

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
        let first = ("fake", "first");
        let selected = ("fake", "chosen");
        assert_eq!(
            configured_models(&config).collect::<Vec<_>>(),
            [selected, first]
        );
        assert!(!config.active_model_config().unwrap().stream);

        for alias in [None, Some(" "), Some("missing")] {
            config.active_provider = alias.map(str::to_owned);
            assert_eq!(
                configured_models(&config).collect::<Vec<_>>(),
                [first, selected]
            );
        }
    }

    #[test]
    fn configured_projection_preserves_alias_order_route_identity_and_live_model() {
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "active_provider": "z-selected",
            "providers": {
                "a-codex": {"provider": "codex", "model": "shared"},
                "b-alt": {"provider": "open", "model": "alternate"},
                "c-alias": {"provider": "open", "model": "shared"},
                "d-fake": {"provider": "fake", "model": "local"},
                "z-selected": {
                    "provider": "open", "model": "shared", "reasoning_efforts": ["high"]
                }
            }
        }))
        .unwrap();
        let active = Some(ModelRef::new("open", "live-only"));
        let reasoning = ReasoningConfig::default();
        let (local, inactive) = local_model_options(&config, &active, &reasoning);
        let local = local();
        let inactive = cached_inactive_model_options(inactive, |_| None);
        let fallback = selection_summary(&config, &active, &reasoning, Ok(None));

        assert_eq!(
            local
                .models
                .iter()
                .map(|model| model.name.as_str())
                .collect::<Vec<_>>(),
            ["live-only", "shared", "alternate"],
        );
        assert_eq!(
            inactive
                .iter()
                .map(|model| (model.provider.as_str(), model.name.as_str()))
                .collect::<Vec<_>>(),
            [("codex", "shared"), ("fake", "local")],
        );
        assert_eq!(local.efforts, ["none", "high"]);
        assert_eq!(fallback.efforts, local.efforts);
        assert_eq!(
            serde_json::to_vec(&local.models).unwrap(),
            serde_json::to_vec(&fallback.models).unwrap(),
        );
    }
}
