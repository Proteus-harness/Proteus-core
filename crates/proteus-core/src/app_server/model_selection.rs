pub(super) use proteus_contracts::app_protocol::config::ModelOption;

use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

use crate::{
    contracts::{ModelCatalog, ModelCatalogEntry},
    core::{AppConfig, ProviderProfileConfig, RuntimeRegistry},
    domain::{ModelRef, ReasoningConfig},
};

pub(super) struct SelectionSummary {
    pub models: Vec<ModelOption>,
    pub efforts: Vec<String>,
    pub error: Option<String>,
}

impl SelectionSummary {
    /// Project the active descriptor, not every provider listed in a menu.
    /// The bound process has already described this model when loading its
    /// hosted tools. A catalogue or a preset cannot grant a capability that
    /// RequestShaper will remove. Only edit the presentation snapshot.
    pub(super) fn project_active_reasoning(
        &mut self,
        registry: &RuntimeRegistry,
        active: Option<&ModelRef>,
        reasoning: &mut ReasoningConfig,
    ) {
        let Some(active) = active else { return };
        if !matches!(registry.model_capabilities(active), Ok(Some(caps)) if !caps.supports_reasoning_config)
        {
            return;
        }

        *reasoning = ReasoningConfig::default();
        self.efforts.clear();
        if let Some(row) = self
            .models
            .iter_mut()
            .find(|row| row.provider == active.provider && row.name == active.model)
        {
            row.reasoning_efforts.clear();
            row.default_reasoning_effort = None;
        }
    }
}

const INACTIVE_CATALOG_LIMIT: Duration = Duration::from_secs(6);
const INACTIVE_CATALOG_CONCURRENCY: usize = 4;

// Shared readers project directly into their final rows; a private catalogue
// can still transfer its strings without cloning any entry.
fn append_discovered_options(
    options: &mut Vec<ModelOption>,
    provider: &str,
    catalog: Arc<ModelCatalog>,
) {
    let project = |model: ModelCatalogEntry| ModelOption {
        provider: provider.to_owned(),
        name: model.id,
        label: model.display_name,
        description: model.description,
        hidden: model.hidden,
        reasoning_efforts: model.reasoning_efforts,
        default_reasoning_effort: model.default_reasoning_effort,
    };
    match Arc::try_unwrap(catalog) {
        Ok(catalog) => options.extend(catalog.models.into_iter().map(project)),
        Err(catalog) => options.extend(catalog.models.iter().cloned().map(project)),
    }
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
pub(super) async fn inactive_model_catalogs<'a>(
    config: &'a AppConfig,
    active: Option<&ModelRef>,
    registry: &RuntimeRegistry,
) -> InactiveModelCatalogs<'a> {
    let groups = configured_inactive_model_groups(config, active);
    let deadline = Instant::now() + INACTIVE_CATALOG_LIMIT;
    // Reserve each provider's place before discovery. Unordered completion
    // can refill any slot immediately without reordering the picker.
    let mut rows: Vec<_> = groups
        .into_iter()
        .map(|(provider, models)| (provider, models, None))
        .collect();
    let mut in_flight = FuturesUnordered::new();
    for (provider, _, result) in &mut rows {
        if in_flight.len() == INACTIVE_CATALOG_CONCURRENCY {
            in_flight.next().await;
        }
        in_flight.push(async move {
            *result = if Instant::now() < deadline
                && let Ok(Ok(catalog)) = timeout_at(
                    deadline,
                    registry.interactive_inactive_model_catalog(provider),
                )
                .await
            {
                catalog
            } else {
                registry.last_shared_model_catalog(provider)
            };
        });
    }
    in_flight.collect::<()>().await;
    InactiveModelCatalogs(rows)
}

pub(super) fn cached_inactive_model_catalogs<'a>(
    groups: ConfiguredModelGroups<'a>,
    mut last_catalog: impl FnMut(&str) -> Option<Arc<ModelCatalog>>,
) -> InactiveModelCatalogs<'a> {
    from_cached_catalogs(
        groups
            .into_iter()
            .map(|(provider, models)| (provider, models, last_catalog(provider))),
    )
}

type InactiveModelGroup<'a> = (&'a str, Vec<&'a str>, Option<Arc<ModelCatalog>>);

pub(super) struct InactiveModelCatalogs<'a>(Vec<InactiveModelGroup<'a>>);

impl InactiveModelCatalogs<'_> {
    /// Project into the status response, not a second vector of model rows.
    /// A present empty catalog is authoritative, not a reason to use presets.
    pub(super) fn append_to(self, options: &mut Vec<ModelOption>) {
        let additional = self
            .0
            .iter()
            .try_fold(0usize, |total, (_, models, catalog)| {
                total.checked_add(
                    catalog
                        .as_ref()
                        .map_or(models.len(), |catalog| catalog.models.len()),
                )
            });
        if let Some(additional) = additional {
            let _ = options.try_reserve_exact(additional);
        }
        for (provider, models, catalog) in self.0 {
            match catalog {
                Some(catalog) => append_discovered_options(options, provider, catalog),
                None => options.extend(
                    models
                        .into_iter()
                        .map(|model| configured_option(provider, model)),
                ),
            }
        }
    }
}

fn from_cached_catalogs<'a>(
    groups: impl IntoIterator<Item = InactiveModelGroup<'a>>,
) -> InactiveModelCatalogs<'a> {
    InactiveModelCatalogs(
        groups
            .into_iter()
            .filter(|(_, models, catalog)| {
                catalog
                    .as_ref()
                    .map_or(!models.is_empty(), |catalog| !catalog.models.is_empty())
            })
            .collect(),
    )
}

pub(super) fn discovered_efforts(catalog: &ModelCatalog, active: &ModelRef) -> Vec<String> {
    catalog
        .models
        .iter()
        .find(|model| model.id == active.model)
        .map(|model| model.reasoning_efforts.clone())
        .unwrap_or_default()
}

pub(super) fn selection_summary(
    config: &AppConfig,
    active: &Option<ModelRef>,
    reasoning: &ReasoningConfig,
    catalog: anyhow::Result<Option<Arc<ModelCatalog>>>,
) -> SelectionSummary {
    let Some(active) = active else {
        return SelectionSummary {
            models: Vec::new(),
            efforts: Vec::new(),
            error: None,
        };
    };
    match catalog {
        Ok(Some(catalog)) => {
            let efforts = discovered_efforts(&catalog, active);
            let mut models = Vec::with_capacity(catalog.models.len());
            append_discovered_options(&mut models, &active.provider, catalog);
            SelectionSummary {
                models,
                efforts,
                error: None,
            }
        }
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
    selected
        .into_iter()
        .chain(&config.providers)
        .filter(|(_, preset)| config.model_enabled(&preset.provider))
}

pub(super) fn configured_inactive_model_groups<'a>(
    config: &'a AppConfig,
    active: Option<&ModelRef>,
) -> ConfiguredModelGroups<'a> {
    let mut seen = BTreeSet::new();
    let mut groups = ConfiguredModelGroups::new();
    // Keep an empty fallback for connections that only have a remote catalog.
    for provider in config.model_connections() {
        if active.is_none_or(|model| model.provider != provider) {
            groups.entry(provider).or_default();
        }
    }
    for (_, profile) in configured_profiles(config) {
        let provider = profile.provider.as_str();
        let model = profile.model.as_str();
        if active.is_none_or(|m| m.provider != provider) && seen.insert((provider, model)) {
            groups.entry(provider).or_default().push(model);
        }
    }
    groups
}

#[derive(Default)]
struct ConfiguredEfforts<'a> {
    values: Vec<String>,
    first: [&'a str; 8],
    seen: Option<HashSet<&'a str>>,
}

impl<'a> ConfiguredEfforts<'a> {
    fn push(&mut self, value: &'a str) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let len = self.values.len();
        let added = if len < self.first.len() {
            if self.first[..len].contains(&value) {
                false
            } else {
                self.first[len] = value;
                true
            }
        } else {
            self.seen
                .get_or_insert_with(|| self.first.into_iter().collect())
                .insert(value)
        };
        if added {
            self.values.push(value.to_owned());
        }
    }

    fn profile(&mut self, profile: &'a ProviderProfileConfig) {
        for effort in profile
            .reasoning_efforts
            .iter()
            .chain(&profile.reasoning.effort)
        {
            self.push(effort);
        }
    }
}

fn configured_selection(
    config: &AppConfig,
    active: &ModelRef,
    reasoning: &ReasoningConfig,
) -> SelectionSummary {
    // Menus retain source order. Index borrowed values only when the common
    // short-list scan no longer bounds the work.
    let mut choices = ConfiguredEfforts::default();
    // Efforts use the raw configured alias first, even if the session switched routes.
    let selected = config.active_provider.as_ref();
    if let Some(profile) = selected.and_then(|id| config.providers.get(id)) {
        choices.profile(profile);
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
            choices.profile(profile);
        }
    }
    if let Some(effort) = reasoning.effort.as_deref() {
        choices.push(effort);
    }
    let mut efforts = choices.values;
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
        let catalogs = cached_inactive_model_catalogs(groups, |provider| {
            calls.push(provider.to_owned());
            None
        });
        let mut inactive = Vec::new();
        catalogs.append_to(&mut inactive);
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
    fn appending_catalogs_keeps_active_order_and_empty_catalog_authority() {
        let shared = Arc::new(ModelCatalog {
            models: vec![ModelCatalogEntry {
                id: "shared".into(),
                display_name: "Shared model".into(),
                description: Some("Offline notes".into()),
                hidden: true,
                reasoning_efforts: vec!["medium".into()],
                default_reasoning_effort: Some("medium".into()),
            }],
        });
        let groups = BTreeMap::from([
            ("cached", vec!["unused"]),
            ("empty", vec!["also-unused"]),
            ("fallback", vec!["local"]),
        ]);
        let mut calls = Vec::new();
        let catalogs = cached_inactive_model_catalogs(groups, |provider| {
            calls.push(provider.to_owned());
            match provider {
                "cached" => Some(shared.clone()),
                "empty" => Some(Arc::new(ModelCatalog { models: Vec::new() })),
                _ => None,
            }
        });
        assert_eq!(calls, ["cached", "empty", "fallback"]);
        let mut rows = vec![row("active", "shared")];
        catalogs.append_to(&mut rows);
        assert_eq!(
            rows,
            [
                row("active", "shared"),
                ModelOption {
                    provider: "cached".into(),
                    name: "shared".into(),
                    label: "Shared model".into(),
                    description: Some("Offline notes".into()),
                    hidden: true,
                    reasoning_efforts: vec!["medium".into()],
                    default_reasoning_effort: Some("medium".into()),
                },
                row("fallback", "local"),
            ]
        );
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
            Ok(Some(Arc::new(ModelCatalog { models: vec![] }))),
        );
        assert!(empty.models.is_empty() && empty.efforts.is_empty() && empty.error.is_none());
    }
}
