pub(super) use proteus_contracts::app_protocol::config::ModelOption;

use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

use crate::{
    contracts::ModelCatalog,
    core::{AppConfig, ProviderProfileConfig, RuntimeRegistry},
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
    resolved_inactive_options(completed)
}

pub(super) fn cached_inactive_model_options(
    groups: ConfiguredModelGroups<'_>,
    mut last_catalog: impl FnMut(&str) -> Option<ModelCatalog>,
) -> Vec<ModelOption> {
    resolved_inactive_options(
        groups
            .into_iter()
            .map(|(provider, models)| (provider, models, last_catalog(provider))),
    )
}

// An empty catalog is authoritative. Only an absent catalog falls back to configured models.
fn resolved_inactive_options<'a>(
    groups: impl IntoIterator<Item = (&'a str, Vec<&'a str>, Option<ModelCatalog>)>,
) -> Vec<ModelOption> {
    let mut options = Vec::new();
    for (provider, models, catalog) in groups {
        match catalog {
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
        Ok(None) => configured_selection(config, active, reasoning),
        Err(error) => SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: Some(format!("{error:#}")),
        },
    }
}

// The selected alias contributes the first row, even when its key sorts last.
// Both projections deduplicate physical models, not aliases.
fn configured_profiles(
    config: &AppConfig,
) -> impl Iterator<Item = (&String, &ProviderProfileConfig)> {
    let selected = config
        .active_provider
        .as_ref()
        .zip(config.selected_provider_profile().ok().flatten());
    selected.into_iter().chain(&config.providers)
}

pub(super) fn configured_inactive_model_groups<'a>(
    config: &'a AppConfig,
    active: Option<&ModelRef>,
) -> ConfiguredModelGroups<'a> {
    let mut seen = BTreeSet::new();
    let mut groups = ConfiguredModelGroups::new();
    for (_, profile) in configured_profiles(config) {
        let provider = profile.provider.as_str();
        let model = profile.model.as_str();
        if active.is_none_or(|m| m.provider != provider) && seen.insert((provider, model)) {
            groups.entry(provider).or_default().push(model);
        }
    }
    groups
}

fn configured_selection(
    config: &AppConfig,
    active: &ModelRef,
    reasoning: &ReasoningConfig,
) -> SelectionSummary {
    let mut efforts = Vec::new();
    let mut push_unique = |value: &str| {
        let value = value.trim();
        if !value.is_empty() && !efforts.iter().any(|item| item == value) {
            efforts.push(value.to_owned());
        }
    };
    let mut add_efforts = |profile: &ProviderProfileConfig| {
        for effort in profile
            .reasoning_efforts
            .iter()
            .chain(&profile.reasoning.effort)
        {
            push_unique(effort);
        }
    };
    // Efforts use the raw configured alias first, even if the session switched routes.
    let selected = config.active_provider.as_ref();
    if let Some(profile) = selected.and_then(|id| config.providers.get(id)) {
        add_efforts(profile);
    }
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for (id, profile) in configured_profiles(config) {
        if profile.provider != active.provider {
            continue;
        }
        if seen.insert(profile.model.as_str()) {
            models.push(configured_option(&active.provider, &profile.model));
        }
        // Distinct aliases for a single row can contribute different efforts.
        if Some(id) != selected && profile.model == active.model {
            add_efforts(profile);
        }
    }
    if let Some(effort) = reasoning.effort.as_deref() {
        push_unique(effort);
    }
    if !efforts.iter().any(|value| value == "none") {
        efforts.insert(0, "none".into());
    }
    if !seen.contains(active.model.as_str()) {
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

    fn routed_models() -> AppConfig {
        serde_json::from_value(serde_json::json!({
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
        .unwrap()
    }

    fn row(provider: &str, name: &str) -> ModelOption {
        ModelOption {
            provider: provider.into(),
            name: name.into(),
            label: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn inactive_configured_groups_keep_order_and_exclude_only_the_active_route() {
        let config = routed_models();
        for provider in [None, Some("open"), Some("codex"), Some("external")] {
            let active = provider.map(|provider| ModelRef::new(provider, "live-only"));
            let mut expected = BTreeMap::from([
                ("codex", vec!["shared"]),
                ("fake", vec!["local"]),
                ("open", vec!["shared", "alternate"]),
            ]);
            if let Some(route) = provider {
                expected.remove(route);
            }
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
        assert!(!config.active_model_config().unwrap().stream);
        let active = Some(ModelRef::new("fake", "first"));
        for (alias, expected) in [
            (Some("z"), ["chosen", "first"]),
            (None, ["first", "chosen"]),
            (Some(" "), ["first", "chosen"]),
            (Some("missing"), ["first", "chosen"]),
        ] {
            config.active_provider = alias.map(str::to_owned);
            let summary =
                selection_summary(&config, &active, &ReasoningConfig::default(), Ok(None));
            assert_eq!(summary.models, expected.map(|name| row("fake", name)));
            assert_eq!(
                configured_inactive_model_groups(&config, None)["fake"],
                expected
            );
        }
    }

    #[test]
    fn configured_projection_preserves_alias_order_route_identity_and_live_model() {
        let config = routed_models();
        let active = Some(ModelRef::new("open", "live-only"));
        let reasoning = ReasoningConfig::default();
        let local = selection_summary(&config, &active, &reasoning, Ok(None));
        let groups = configured_inactive_model_groups(&config, active.as_ref());
        let mut calls = Vec::new();
        let inactive = cached_inactive_model_options(groups, |provider| {
            calls.push(provider.to_owned());
            None
        });
        assert_eq!(calls, ["codex", "fake"]);
        assert_eq!(
            local.models,
            [
                row("open", "live-only"),
                row("open", "shared"),
                row("open", "alternate")
            ]
        );
        assert_eq!(inactive, [row("codex", "shared"), row("fake", "local")]);
        assert_eq!(local.efforts, ["none", "high"]);
        assert_eq!(local.error, None);
    }

    #[test]
    fn fallback_keeps_all_alias_efforts_but_an_empty_catalog_is_authoritative() {
        let mut config: AppConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "a": {"provider": "open", "model": "live", "reasoning_efforts": [" low ", "", "high"]},
                "b": {"provider": "open", "model": "live", "reasoning": {"effort":"medium"}},
                "c": {"provider": "open", "model": "other", "reasoning_efforts": ["skip"]},
                "z": {"provider": "other", "model": "live", "reasoning_efforts": ["high", "none"]},
                "\u{3000}": {"provider": "open", "model": "other", "reasoning_efforts": ["high", "none"]}
            }
        }))
        .unwrap();
        let active = Some(ModelRef::new("open", "live"));
        let reasoning = ReasoningConfig::new(Some(" extra ".into()), false);
        // A different route or a blank alias can supply efforts but not row priority.
        for alias in ["z", "\u{3000}"] {
            config.active_provider = Some(alias.into());
            let local = selection_summary(&config, &active, &reasoning, Ok(None));
            assert_eq!(local.models, [row("open", "live"), row("open", "other")]);
            assert_eq!(local.efforts, ["high", "none", "low", "medium", "extra"]);
        }
        let empty = selection_summary(
            &config,
            &active,
            &reasoning,
            Ok(Some(ModelCatalog { models: vec![] })),
        );
        assert!(empty.models.is_empty() && empty.efforts.is_empty() && empty.error.is_none());
    }
}
