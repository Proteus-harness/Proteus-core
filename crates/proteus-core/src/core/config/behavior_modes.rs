//! Source ownership for named behavior overlays, independent of resolved model settings.
use super::{model_settings::LocalSettings, *};
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct BehaviorSourceMetadata {
    pub writable: bool,
}

type ModeCatalogue = BTreeMap<String, crate::domain::BehaviorModeDefinition>;

/// Both the editable source and the merged source use the same missing-key default.
pub(super) fn source_modes(source: &Value) -> serde_json::Result<ModeCatalogue> {
    decode_modes(source.get("modes"))
}

fn decode_modes(source: Option<&Value>) -> serde_json::Result<ModeCatalogue> {
    match source {
        Some(value) => ModeCatalogue::deserialize(value),
        None => Ok(ModeCatalogue::new()),
    }
}

impl BehaviorSourceMetadata {
    pub(super) fn capture(
        local: Option<&LocalSettings>,
        modes: &ModeCatalogue,
        file: bool,
    ) -> Self {
        let writable = file
            && local.is_some_and(|source| {
                !source.includes
                    && decode_modes(source.modes.as_ref())
                        .is_ok_and(|local_modes| &local_modes == modes)
            });
        Self { writable }
    }
}

impl AppConfig {
    pub(crate) fn validate_behavior_modes(&self) -> Result<()> {
        for (id, definition) in &self.modes {
            anyhow::ensure!(
                !id.trim().is_empty() && id != "_default",
                "behavior mode ID must be nonempty and must not be _default"
            );
            if let Some(title) = &definition.title {
                anyhow::ensure!(
                    !title.trim().is_empty(),
                    "behavior mode title must not be empty"
                );
            }
            for (kind, list) in [("tools", &definition.tools), ("hooks", &definition.hooks)] {
                if let Some(list) = list {
                    let mut seen = std::collections::BTreeSet::new();
                    for value in list {
                        anyhow::ensure!(
                            !value.trim().is_empty() && seen.insert(value),
                            "behavior mode {id:?} has an empty or duplicate {kind} entry"
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
