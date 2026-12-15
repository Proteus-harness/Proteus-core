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
            for level in preset
                .reasoning_efforts
                .iter()
                .chain(&preset.reasoning.effort)
            {
                let value = level.trim();
                if value.is_empty() {
                    continue;
                }
                let choices = levels
                    .0
                    .entry(preset.provider.clone())
                    .or_default()
                    .entry(preset.model.clone())
                    .or_default();
                if !choices.iter().any(|old| old == value) {
                    choices.push(value.to_owned());
                }
            }
        }
        levels
    }

    fn fallback(
        &self,
        provider: &str,
        catalog: &ModelCatalog,
    ) -> Option<&HashMap<String, Vec<String>>> {
        let levels = self.0.get(provider)?;
        catalog
            .models
            .iter()
            .any(|row| {
                row.reasoning_efforts.is_empty()
                    && row.default_reasoning_effort.is_none()
                    && levels.contains_key(&row.id)
            })
            .then_some(levels)
    }

    fn merge(levels: &HashMap<String, Vec<String>>, catalog: &mut ModelCatalog) {
        for row in &mut catalog.models {
            if row.reasoning_efforts.is_empty()
                && row.default_reasoning_effort.is_none()
                && let Some(values) = levels.get(&row.id)
            {
                row.reasoning_efforts.clone_from(values);
            }
        }
    }

    pub(super) fn apply(&self, provider: &str, mut catalog: ModelCatalog) -> ModelCatalog {
        if let Some(levels) = self.fallback(provider, &catalog) {
            Self::merge(levels, &mut catalog);
        }
        catalog
    }

    pub(super) fn shared(
        &self,
        provider: &str,
        mut catalog: Arc<ModelCatalog>,
    ) -> Arc<ModelCatalog> {
        if let Some(levels) = self.fallback(provider, &catalog) {
            Self::merge(levels, Arc::make_mut(&mut catalog));
        }
        catalog
    }
}
