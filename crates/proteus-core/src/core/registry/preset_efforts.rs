//! A catalogue of IDs alone cannot describe reasoning levels. Retain the
//! user's explicit choices for exact routes, without inferring capabilities
//! for other models or editing shared catalogue entries.
use super::{AppConfig, Arc, HashMap, ModelCatalog};

#[derive(Default)]
pub(super) struct PresetEfforts(HashMap<String, HashMap<String, Vec<String>>>);

impl PresetEfforts {
    pub(super) fn from_config(config: &AppConfig) -> Self {
        let mut levels = Self::default();
        for preset in config.providers.values() {
            let mut values = preset
                .reasoning_efforts
                .iter()
                .chain(&preset.reasoning.effort)
                .map(|level| level.trim())
                .filter(|value| !value.is_empty());
            let Some(first) = values.next() else {
                continue;
            };
            // Resolve the route once, and leave all-blank presets unindexed.
            let choices = levels
                .0
                .entry(preset.provider.clone())
                .or_default()
                .entry(preset.model.clone())
                .or_default();
            for value in std::iter::once(first).chain(values) {
                if !choices.iter().any(|old| old == value) {
                    choices.push(value.to_owned());
                }
            }
        }
        levels
    }

    pub(super) fn shared(
        &self,
        provider: &str,
        mut catalog: Arc<ModelCatalog>,
    ) -> Arc<ModelCatalog> {
        let Some(levels) = self.0.get(provider) else {
            return catalog;
        };
        let fallback = |row: &crate::contracts::ModelCatalogEntry| {
            if row.reasoning_efforts.is_empty() && row.default_reasoning_effort.is_none() {
                levels.get(&row.id)
            } else {
                None
            }
        };
        // Only detach the provider's shared snapshot if a row will change.
        if catalog.models.iter().any(|row| fallback(row).is_some()) {
            for row in &mut Arc::make_mut(&mut catalog).models {
                if let Some(values) = fallback(row) {
                    row.reasoning_efforts.clone_from(values);
                }
            }
        }
        catalog
    }
}
