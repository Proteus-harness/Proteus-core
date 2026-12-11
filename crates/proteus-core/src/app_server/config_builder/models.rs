mod persistence;
use super::*;
use crate::core::{ModelSourceEdits, ProviderProfileConfig};
pub(super) use persistence::{json_presets, json_roles, toml_presets, toml_roles};

pub(super) struct RoleModelEdit<'a> {
    name: &'a str,
    model: Option<&'a str>,
    child_choice: bool,
}

pub(super) fn changed_roles<'a>(
    config: &'a AppConfig,
    baseline: Option<&'a AppConfig>,
) -> impl Iterator<Item = RoleModelEdit<'a>> {
    config.model_source.roles.iter().filter_map(move |role| {
        if !role.editable {
            return None;
        }
        let previous = baseline?
            .model_source
            .roles
            .iter()
            .find(|old| old.name == role.name)?;
        (previous.model != role.model).then_some(RoleModelEdit {
            name: &role.name,
            model: role.model.as_deref(),
            child_choice: previous.child_choice,
        })
    })
}

/// Prefer exact source intent unless a typed caller deliberately changed the
/// resolved selection after loading (the existing persistence helper contract).
pub(super) fn source_choice(config: &AppConfig) -> Option<&str> {
    if config.active_provider == config.model_source.resolved_choice {
        if let Some(choice) = &config.model_source.choice {
            return choice.as_deref();
        }
    }
    config.active_provider.as_deref()
}

pub(super) fn choice_writable(config: &AppConfig) -> bool {
    config.model_source.choice.is_none() || config.model_source.choice_writable
}

pub(super) fn presets(config: &AppConfig) -> BTreeMap<String, ConfigBuilderModelPreset> {
    config
        .providers
        .iter()
        .map(|(name, preset)| {
            (
                name.clone(),
                ConfigBuilderModelPreset {
                    provider: preset.provider.clone(),
                    model: preset.model.clone(),
                    stream: preset.stream,
                    reasoning: preset.reasoning.clone(),
                    reasoning_efforts: preset.reasoning_efforts.clone(),
                },
            )
        })
        .collect()
}

/// Compare the editable values against the loaded profile without building a
/// second owned catalogue. Both maps iterate in sorted key order.
pub(super) fn presets_match(
    config: &AppConfig,
    models: &BTreeMap<String, ConfigBuilderModelPreset>,
) -> bool {
    config.providers.len() == models.len()
        && config
            .providers
            .iter()
            .zip(models)
            .all(|((alias, configured), (name, preset))| {
                let ConfigBuilderModelPreset {
                    provider,
                    model,
                    stream,
                    reasoning,
                    reasoning_efforts,
                } = preset;
                alias == name
                    && &configured.provider == provider
                    && &configured.model == model
                    && &configured.stream == stream
                    && &configured.reasoning == reasoning
                    && &configured.reasoning_efforts == reasoning_efforts
            })
}

pub(super) fn roles(config: &AppConfig) -> Vec<ConfigBuilderModelRole> {
    config
        .model_source
        .roles
        .iter()
        .map(|role| ConfigBuilderModelRole {
            name: role.name.clone(),
            model: role.model.clone(),
            editable: role.editable,
            description: role.description.clone(),
        })
        .collect()
}

pub(super) fn proposal(
    baseline: &AppConfig,
    selected: Option<Option<String>>,
    models: Option<BTreeMap<String, ConfigBuilderModelPreset>>,
    role_models: Option<BTreeMap<String, Option<String>>>,
) -> Result<Option<ModelSourceEdits>> {
    if selected.is_some() {
        anyhow::ensure!(
            choice_writable(baseline),
            "model selection is read-only in this source"
        );
    }
    if let Some(Some(name)) = &selected {
        anyhow::ensure!(!name.trim().is_empty(), "model alias must not be empty");
        anyhow::ensure!(
            models.as_ref().map_or_else(
                || baseline.providers.contains_key(name),
                |models| { models.contains_key(name) }
            ),
            "model alias {name:?} is not defined"
        );
    }
    let presets = models
        .filter(|models| !presets_match(baseline, models))
        .map(|models| {
            models
                .into_iter()
                .map(|(name, preset)| {
                    anyhow::ensure!(!name.trim().is_empty(), "model aliases must not be empty");
                    anyhow::ensure!(
                        !preset.provider.trim().is_empty() && !preset.model.trim().is_empty(),
                        "model {name:?} needs a connection and model ID"
                    );
                    anyhow::ensure!(
                        preset
                            .reasoning
                            .effort
                            .as_ref()
                            .is_none_or(|v| !v.trim().is_empty()),
                        "model {name:?} has an empty effort"
                    );
                    Ok((
                        name,
                        ProviderProfileConfig {
                            provider: preset.provider,
                            model: preset.model,
                            stream: preset.stream,
                            reasoning: preset.reasoning,
                            reasoning_efforts: preset.reasoning_efforts,
                        },
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()
        })
        .transpose()?;
    let selected = selected.filter(|value| value.as_deref() != source_choice(baseline));
    let roles = role_models
        .into_iter()
        .flatten()
        .filter(|(name, value)| {
            baseline
                .model_source
                .roles
                .iter()
                .find(|role| &role.name == name)
                .is_none_or(|role| &role.model != value)
        })
        .collect::<BTreeMap<_, _>>();
    if presets.is_none() && selected.is_none() && roles.is_empty() {
        return Ok(None);
    }
    Ok(Some(ModelSourceEdits {
        selected,
        presets,
        roles,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_catalogue_comparison_matches_the_public_projection() {
        let mut config = AppConfig::default();
        config.providers.insert(
            "local-alias".into(),
            ProviderProfileConfig {
                provider: "local-connection".into(),
                model: "model".into(),
                stream: true,
                reasoning: crate::domain::ReasoningConfig::new(Some("large".into()), false)
                    .with_budget_tokens(Some(122)),
                reasoning_efforts: vec!["small".into(), "large".into()],
            },
        );
        let expected = presets(&config);
        assert!(presets_match(&config, &expected));
        assert!(
            proposal(&config, None, Some(expected.clone()), None)
                .unwrap()
                .is_none()
        );

        // Same length is insufficient: keys and every editable field matter.
        let mut renamed = expected.clone();
        let original = renamed.remove("local-alias").unwrap();
        renamed.insert("new-alias".into(), original);
        assert!(!presets_match(&config, &renamed));
        assert!(!presets_match(&config, &BTreeMap::new()));
        let removed = Some("local-alias".to_owned());
        assert!(proposal(&config, Some(removed.clone()), None, None).is_ok());
        assert!(proposal(&config, Some(removed), Some(renamed.clone()), None).is_err());
        let added = Some("new-alias".to_owned());
        assert!(proposal(&config, Some(added.clone()), Some(renamed), None).is_ok());
        assert!(proposal(&config, Some(added), None, None).is_err());

        let edits: [fn(&mut ConfigBuilderModelPreset); 7] = [
            |p| p.provider.push('-'),
            |p| p.model.push('-'),
            |p| p.stream = !p.stream,
            |p| p.reasoning.effort = None,
            |p| p.reasoning.summary = true,
            |p| p.reasoning.budget_tokens = None,
            |p| p.reasoning_efforts.reverse(),
        ];
        for edit in edits {
            let mut changed = expected.clone();
            edit(changed.get_mut("local-alias").unwrap());
            assert_ne!(changed, expected);
            assert!(!presets_match(&config, &changed));
            assert!(
                proposal(&config, None, Some(changed), None)
                    .unwrap()
                    .unwrap()
                    .presets
                    .is_some()
            );
        }
    }
}
