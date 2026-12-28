//! Session setting presentation and mutation shared by HTTP, extensions and ACP.

use std::{borrow::Borrow, sync::Arc};

use anyhow::Result;
use proteus_contracts::app_protocol::settings::{
    SessionSetting, SessionSettingChoice, SessionSettingControl, SessionSettingUpdate,
};

use super::model_selection::{
    ModelOption, SelectionSummary, discovered_efforts, selection_summary,
};
use super::session_selection::SelectionUpdate;
use crate::domain::{ModelRef, PermissionMode, ReasoningConfig};
use crate::{
    contracts::{ModelCatalog, ModelCatalogEntry},
    core::{ModelNameScope, RuntimeExecutionState},
};

const MODEL_OPTION_PREFIX: &str = "model/";
const DEFAULT_EFFORT: &str = "_default";

#[derive(Debug)]
pub(super) struct InvalidSessionSetting(String);

impl std::fmt::Display for InvalidSessionSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for InvalidSessionSetting {}

impl InvalidSessionSetting {
    fn unavailable(id: &str) -> Self {
        Self(format!("unknown or unavailable session setting {id:?}"))
    }

    fn wrong_type() -> Self {
        Self("select settings require a string value".into())
    }

    fn absent(id: &str) -> Self {
        Self(format!("value is absent from session setting {id:?}"))
    }
}

fn select_value(value: serde_json::Value) -> Result<String> {
    match value {
        serde_json::Value::String(value) => Ok(value),
        _ => Err(InvalidSessionSetting::wrong_type().into()),
    }
}

fn choice(
    value: impl Into<String>,
    name: impl Into<String>,
    description: Option<String>,
) -> SessionSettingChoice {
    SessionSettingChoice {
        value: value.into(),
        name: name.into(),
        description,
    }
}

fn select(
    id: impl Into<String>,
    name: impl Into<String>,
    category: &str,
    value: String,
    options: Vec<SessionSettingChoice>,
) -> SessionSetting {
    SessionSetting {
        id: id.into(),
        name: name.into(),
        category: Some(category.into()),
        control: SessionSettingControl::Select { value, options },
    }
}

pub(super) fn render(
    mode: PermissionMode,
    active: &Option<ModelRef>,
    reasoning: &ReasoningConfig,
    summary: &SelectionSummary,
) -> Vec<SessionSetting> {
    render_catalog(
        mode,
        active,
        reasoning,
        summary.models.iter(),
        &summary.efforts,
        summary.error.is_some(),
        |model| choice(&model.name, &model.label, model.description.clone()),
    )
}

// ACP only needs settings choices, not the ModelOption catalogue that HTTP
// also publishes. Project admitted models directly, transferring unique rows.
fn render_discovered(
    mode: PermissionMode,
    active: &ModelRef,
    reasoning: &ReasoningConfig,
    catalog: Arc<ModelCatalog>,
    efforts: &[String],
) -> Vec<SessionSetting> {
    let active_name = Some(active.model.as_str());
    let effort = reasoning.effort.as_deref();
    let visible = |model: &ModelCatalogEntry| model_visible(&model.id, model.hidden, active_name);
    match Arc::try_unwrap(catalog) {
        Ok(catalog) => render_selection(
            mode,
            active_name,
            effort,
            catalog
                .models
                .into_iter()
                .filter(visible)
                .map(|model| choice(model.id, model.display_name, model.description)),
            efforts,
            false,
        ),
        Err(catalog) => render_selection(
            mode,
            active_name,
            effort,
            catalog
                .models
                .iter()
                .filter(|model| visible(model))
                .map(|model| choice(&model.id, &model.display_name, model.description.clone())),
            efforts,
            false,
        ),
    }
}

// Discovery is transport-specific; the admitted rows and settings are not.
// Borrow HTTP's rows and move ACP's without copying either full catalogue.
fn render_catalog<T: Borrow<ModelOption>>(
    mode: PermissionMode,
    active: &Option<ModelRef>,
    reasoning: &ReasoningConfig,
    models: impl Iterator<Item = T>,
    efforts: &[String],
    catalog_failed: bool,
    into_choice: impl FnMut(T) -> SessionSettingChoice,
) -> Vec<SessionSetting> {
    let active_name = active.as_ref().map(|model| model.model.as_str());
    render_selection(
        mode,
        active_name,
        reasoning.effort.as_deref(),
        models
            .filter(|model| {
                let model = model.borrow();
                model_visible(&model.name, model.hidden, active_name)
            })
            .map(into_choice),
        efforts,
        catalog_failed,
    )
}

// A hidden model stays selectable only while it is the active model.
fn model_visible(name: &str, hidden: bool, active_name: Option<&str>) -> bool {
    !hidden || Some(name) == active_name
}

fn render_selection(
    mode: PermissionMode,
    active_name: Option<&str>,
    effort: Option<&str>,
    models: impl Iterator<Item = SessionSettingChoice>,
    effort_options: &[String],
    catalog_failed: bool,
) -> Vec<SessionSetting> {
    // Preserve the active legacy value without advertising it as a new choice.
    let mode_choices = PermissionMode::SELECTABLE
        .into_iter()
        .chain((mode == PermissionMode::Auto).then_some(PermissionMode::Auto))
        .map(|mode| match mode {
            PermissionMode::Plan => choice(mode.as_str(), "Только чтение",
                Some("Доступны только инструменты, объявленные как чтение. Остальные вызовы запрещены.".into())),
            PermissionMode::Normal => choice(mode.as_str(), "С подтверждением",
                Some("Подтверждения и запреты определяются правилами выбранного профиля.".into())),
            PermissionMode::FullAccess => choice(mode.as_str(), "Полный доступ",
                Some("Вызовы не требуют подтверждения. Явные запреты правил и ограничения среды сохраняются.".into())),
            PermissionMode::Auto => choice(
                mode.as_str(),
                "Автоматически (прежний режим)",
                Some("Разрешены инструменты чтения и записи; команды, сеть и опасные инструменты запрещены.".into()),
            ),
        });
    let mut settings = vec![select(
        "mode",
        "Permissions",
        "mode",
        mode.as_str().to_owned(),
        mode_choices.collect(),
    )];
    if catalog_failed {
        return settings;
    }
    // Use a separate choice buffer instead of retaining the owned model
    // catalog's allocation when most entries were hidden.
    let mut choices = Vec::new();
    choices.extend(models);
    if !choices.is_empty() {
        settings.push(select(
            "model",
            "Model",
            "model",
            active_name.unwrap_or_default().to_owned(),
            choices,
        ));
    }
    if !effort_options.is_empty() {
        let mut efforts = Vec::with_capacity(1 + effort_options.len());
        efforts.push(choice(
            DEFAULT_EFFORT,
            "Default",
            Some("Let the provider choose the reasoning effort".into()),
        ));
        efforts.extend(
            effort_options
                .iter()
                .map(|effort| choice(format!("effort:{effort}"), effort, None)),
        );
        settings.push(select(
            "reasoning_effort",
            "Reasoning",
            "thought_level",
            effort
                .map(|effort| format!("effort:{effort}"))
                .unwrap_or_else(|| DEFAULT_EFFORT.into()),
            efforts,
        ));
    }
    settings
}

/// Compose every session setting from an already resolved model selection.
/// HTTP's local projection must not start a second catalog discovery.
pub(super) async fn compose(
    server: &super::AppServerHandle,
    state: &RuntimeExecutionState,
    summary: &SelectionSummary,
) -> Vec<SessionSetting> {
    with_behavior(
        server,
        state,
        render(
            state.permission_mode,
            &state.model_ref,
            &state.reasoning,
            summary,
        ),
    )
    .await
}

fn behavior_setting(
    modes: &std::collections::BTreeMap<String, crate::domain::BehaviorModeDefinition>,
    selected: Option<String>,
) -> SessionSetting {
    use super::session_behavior::DEFAULT;

    let mut options = Vec::with_capacity(1 + modes.len());
    options.push(choice(DEFAULT, "Из конфига", None));
    options.extend(
        modes
            .iter()
            .map(|(id, mode)| choice(id, mode.title.as_ref().unwrap_or(id), None)),
    );
    select(
        "behavior_mode",
        "Режим поведения",
        "behavior",
        selected.unwrap_or_else(|| DEFAULT.into()),
        options,
    )
}

async fn with_behavior(
    server: &super::AppServerHandle,
    state: &RuntimeExecutionState,
    mut settings: Vec<SessionSetting>,
) -> Vec<SessionSetting> {
    // The choice, available modes and effective tools must all refer to
    // the same generation, even when model discovery takes a while.
    let snapshot = &state.runtime;
    let baseline = snapshot.assembly_plan.authored_config();
    if !baseline.modes.is_empty() {
        let selection = super::session_behavior::resolved(state.behavior.clone(), baseline);
        settings.insert(0, behavior_setting(&baseline.modes, selection.selected));
    }
    let (Some(store), Some(model)) = (server.runtime.session_store(), state.model_ref.as_ref())
    else {
        return settings;
    };
    let resolved = match snapshot.registry.model_session_options(model) {
        Ok(options) => crate::core::model_session_options::effective(store, model, options).await,
        Err(error) => Err(error),
    };
    match resolved {
        Ok(Some(chosen)) => settings.extend(chosen.map(|(option, value)| {
            select(
                option_id(model, &option.id),
                option.name,
                "model_option",
                value,
                option.choices,
            )
        })),
        Ok(None) => {}
        Err(error) => eprintln!("warning: cannot read model session options: {error:#}"),
    }
    settings
}

fn option_id(model: &ModelRef, name: &str) -> String {
    [MODEL_OPTION_PREFIX, &model.provider, "/", name].concat()
}

fn option_name<'a>(model: &ModelRef, id: &'a str) -> Option<&'a str> {
    id.strip_prefix(MODEL_OPTION_PREFIX)?
        .strip_prefix(model.provider.as_str())?
        .strip_prefix('/')
}

impl super::AppServerHandle {
    async fn set_model_option(&self, update: SessionSettingUpdate) -> Result<()> {
        let _transition = self.settings_transition.lock().await;
        let RuntimeExecutionState {
            runtime,
            model_ref: active,
            ..
        } = self.runtime.configuration_view().await;
        let model = active.ok_or_else(|| InvalidSessionSetting::unavailable(&update.id))?;
        let options = runtime.registry.model_session_options(&model)?;
        let option = option_name(&model, &update.id)
            .and_then(|name| options.into_iter().find(|option| option.id == name))
            .ok_or_else(|| InvalidSessionSetting::unavailable(&update.id))?;
        let value = select_value(update.value)?;
        if !option.allows(&value) {
            return Err(InvalidSessionSetting::absent(&update.id).into());
        }
        let store = self
            .runtime
            .session_store()
            .ok_or_else(|| InvalidSessionSetting::unavailable(&update.id))?;
        crate::core::model_session_options::set(store, model, option.id, value).await
    }

    pub async fn session_settings(&self) -> Vec<SessionSetting> {
        let mut state = self.runtime.configuration_view().await;
        let snapshot = &state.runtime;
        let active = &state.model_ref;
        let catalog = snapshot.registry.interactive_model_catalog().await;
        let settings = match (active.as_ref(), catalog) {
            (Some(active_model), Ok(Some(catalog))) => {
                let mut projected = SelectionSummary {
                    models: Vec::new(),
                    efforts: discovered_efforts(&catalog, active_model),
                    error: None,
                };
                projected.project_active_reasoning(
                    &snapshot.registry,
                    Some(active_model),
                    &mut state.reasoning,
                );
                render_discovered(
                    state.permission_mode,
                    active_model,
                    &state.reasoning,
                    catalog,
                    &projected.efforts,
                )
            }
            (_, catalog) => {
                let mut summary = selection_summary(
                    snapshot.assembly_plan.config(),
                    active,
                    &state.reasoning,
                    catalog,
                );
                summary.project_active_reasoning(
                    &snapshot.registry,
                    active.as_ref(),
                    &mut state.reasoning,
                );
                render_catalog(
                    state.permission_mode,
                    active,
                    &state.reasoning,
                    summary.models.into_iter(),
                    &summary.efforts,
                    summary.error.is_some(),
                    |model| choice(model.name, model.label, model.description),
                )
            }
        };
        with_behavior(self, &state, settings).await
    }

    pub async fn set_session_setting(&self, update: SessionSettingUpdate) -> Result<()> {
        // These settings are owned by the session and profile, not the
        // provider's model catalogue or its presentation choices.
        if update.id.starts_with(MODEL_OPTION_PREFIX) {
            return self.set_model_option(update).await;
        }
        if update.id == "mode" {
            let value = select_value(update.value)?;
            // Older clients may still submit a cached legacy choice.
            let mode = PermissionMode::SELECTABLE
                .into_iter()
                .chain([PermissionMode::Auto])
                .find(|mode| mode.as_str() == value)
                .ok_or_else(|| InvalidSessionSetting::absent(&update.id))?;
            return self
                .set_behavior_permission(super::session_behavior::PermissionUpdate::Remember(mode))
                .await;
        }
        if update.id == "behavior_mode" {
            let baseline = self.authored_profile().await;
            if baseline.modes.is_empty() {
                return Err(InvalidSessionSetting::unavailable(&update.id).into());
            }
            let value = select_value(update.value)?;
            if value != super::session_behavior::DEFAULT && !baseline.modes.contains_key(&value) {
                return Err(InvalidSessionSetting::absent(&update.id).into());
            }
            drop(baseline);
            return self.set_behavior_mode(value).await;
        }
        if update.id == "model" && update.value.is_object() {
            let model: ModelRef = serde_json::from_value(update.value).map_err(|_| {
                InvalidSessionSetting("model selection requires provider and model".into())
            })?;
            if model.provider.trim().is_empty() || model.model.trim().is_empty() {
                return Err(InvalidSessionSetting(
                    "model provider and name must not be empty".into(),
                )
                .into());
            }
            return super::session_model::select(self, model).await;
        }
        if update.id == "reasoning_effort" && update.value.is_object() {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct DefaultEffort {
                model: ModelRef,
                if_unset: String,
            }
            let choice: DefaultEffort = serde_json::from_value(update.value)
                .map_err(|_| InvalidSessionSetting::absent(&update.id))?;
            let effort = choice
                .if_unset
                .strip_prefix("effort:")
                .filter(|effort| !effort.trim().is_empty())
                .ok_or_else(|| InvalidSessionSetting::absent(&update.id))?;
            return self
                .update_selection(SelectionUpdate::DefaultReasoningEffort {
                    model: choice.model,
                    effort: effort.into(),
                })
                .await;
        }
        if !matches!(update.id.as_str(), "model" | "reasoning_effort") {
            return Err(InvalidSessionSetting::unavailable(&update.id).into());
        }
        let state = self.runtime.configuration_view().await;
        let model = state
            .model_ref
            .as_ref()
            .ok_or_else(|| InvalidSessionSetting::unavailable(&update.id))?;
        let config = state.runtime.assembly_plan.config();
        let registry = &state.runtime.registry;
        if update.id == "reasoning_effort" {
            if update.value == DEFAULT_EFFORT {
                return self.set_reasoning_effort(None).await;
            }
            let offered = |catalog: &crate::contracts::ModelCatalog| {
                let choices = catalog
                    .models
                    .iter()
                    .find(|row| row.id == model.model)
                    .map(|row| row.reasoning_efforts.as_slice())
                    .unwrap_or_default();
                strict_effort(&update.value, choices)
            };
            let known = registry
                .admit_cached_model_choice(&model.provider, |catalog| offered(catalog).ok());
            let (effort, catalog) = match known {
                Some((effort, catalog)) => (effort, Some(catalog)),
                None => {
                    let effort = match registry.interactive_model_catalog().await {
                        Ok(Some(catalog)) => offered(&catalog)?,
                        Ok(None) => {
                            let local = selection_summary(
                                config,
                                &state.model_ref,
                                &state.reasoning,
                                Ok(None),
                            );
                            strict_effort(&update.value, &local.efforts)?
                        }
                        Err(_) => return Err(InvalidSessionSetting::unavailable(&update.id).into()),
                    };
                    (effort, None)
                }
            };
            return self
                .update_selection(SelectionUpdate::AdmittedReasoningEffort {
                    state,
                    effort,
                    catalog,
                })
                .await;
        }
        let from_catalog = |catalog: &crate::contracts::ModelCatalog,
                            scope: fn(String) -> ModelNameScope| {
            let names = catalog
                .models
                .iter()
                .filter(|row| model_visible(&row.id, row.hidden, Some(&model.model)))
                .map(|row| row.id.as_str());
            model_preference(&update.value, model, scope, names)
        };
        let known = match registry.last_shared_model_catalog(&model.provider) {
            Some(catalog) => from_catalog(&catalog, ModelNameScope::Picker),
            None => model_preference(
                &update.value,
                model,
                ModelNameScope::Picker,
                config
                    .providers
                    .values()
                    .filter(|profile| profile.provider == model.provider)
                    .map(|profile| profile.model.as_str()),
            ),
        };
        let selection = if let Ok(known) = known {
            known
        } else {
            match registry.interactive_model_catalog().await {
                Ok(Some(catalog)) => from_catalog(&catalog, ModelNameScope::Discovered)?,
                Ok(None) => {
                    let local =
                        selection_summary(config, &state.model_ref, &state.reasoning, Ok(None));
                    model_preference(
                        &update.value,
                        model,
                        ModelNameScope::Discovered,
                        local.models.iter().map(|row| row.name.as_str()),
                    )?
                }
                Err(_) => return Err(InvalidSessionSetting::unavailable(&update.id).into()),
            }
        };
        drop(state);
        self.update_selection(selection).await
    }
}

// Admit against IDs without constructing client controls and labels.
fn model_preference<'a>(
    value: &serde_json::Value,
    active: &ModelRef,
    scope: fn(String) -> ModelNameScope,
    visible: impl Iterator<Item = &'a str>,
) -> Result<SelectionUpdate, InvalidSessionSetting> {
    let mut visible = visible.peekable();
    visible
        .peek()
        .ok_or_else(|| InvalidSessionSetting::unavailable("model"))?;
    let value = value
        .as_str()
        .ok_or_else(InvalidSessionSetting::wrong_type)?;
    if !visible.any(|name| name == value) {
        return Err(InvalidSessionSetting::absent("model"));
    }
    Ok(SelectionUpdate::Model {
        model: value.to_owned(),
        scope: scope(active.provider.clone()),
    })
}

fn strict_effort(
    value: &serde_json::Value,
    choices: &[String],
) -> Result<String, InvalidSessionSetting> {
    if choices.is_empty() {
        return Err(InvalidSessionSetting::unavailable("reasoning_effort"));
    }
    value
        .as_str()
        .ok_or_else(InvalidSessionSetting::wrong_type)?
        .strip_prefix("effort:")
        .filter(|effort| choices.iter().any(|choice| choice == effort))
        .map(str::to_owned)
        .ok_or_else(|| InvalidSessionSetting::absent("reasoning_effort"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behavior_setting_renders_captured_modes_in_id_order() {
        use super::super::session_behavior::DEFAULT;
        use crate::domain::BehaviorModeDefinition;

        let modes = std::collections::BTreeMap::from([
            (
                "quiet".into(),
                BehaviorModeDefinition {
                    title: Some("Тихий 🦀".into()),
                    ..Default::default()
                },
            ),
            ("inherit".into(), BehaviorModeDefinition::default()),
        ]);
        for (selected, expected) in [(None, DEFAULT), (Some("quiet".to_owned()), "quiet")] {
            let setting = behavior_setting(&modes, selected);
            assert_eq!(setting.id, "behavior_mode");
            assert_eq!(setting.name, "Режим поведения");
            assert_eq!(setting.category.as_deref(), Some("behavior"));
            let SessionSettingControl::Select { value, options } = setting.control else {
                panic!("behavior setting must be a select");
            };
            assert_eq!(value, expected);
            let options = options
                .iter()
                .map(|choice| {
                    assert!(choice.description.is_none());
                    (choice.value.as_str(), choice.name.as_str())
                })
                .collect::<Vec<_>>();
            assert_eq!(
                options,
                [
                    (DEFAULT, "Из конфига"),
                    ("inherit", "inherit"),
                    ("quiet", "Тихий 🦀"),
                ]
            );
        }
    }

    #[test]
    fn model_option_id_matches_the_complete_active_provider() {
        let model = ModelRef::new("local/demo", "test");
        assert_eq!(
            option_name(&model, &option_id(&model, "level")),
            Some("level")
        );
        assert_eq!(option_name(&model, "model/local/demo2/level"), None);
        assert_eq!(option_name(&model, "model/local/demo"), None);
    }

    #[test]
    fn discovered_choices_match_owned_settings_with_hidden_and_selected_models() {
        let active = ModelRef::new("route", "active");
        let mut reasoning = ReasoningConfig::default();
        reasoning.effort = Some("medium".into());
        let models = ["other", "active", "hidden", "empty"]
            .into_iter()
            .map(|id| ModelCatalogEntry {
                id: id.into(),
                display_name: format!("{id} model 🦀"),
                description: (id != "empty").then(|| "описание".into()),
                hidden: matches!(id, "active" | "hidden"),
                reasoning_efforts: vec!["medium".into()],
                default_reasoning_effort: Some("medium".into()),
            })
            .collect::<Vec<_>>();
        let summary = SelectionSummary {
            models: models
                .iter()
                .map(|model| ModelOption {
                    provider: "route".into(),
                    name: model.id.clone(),
                    label: model.display_name.clone(),
                    description: model.description.clone(),
                    hidden: model.hidden,
                    reasoning_efforts: model.reasoning_efforts.clone(),
                    default_reasoning_effort: model.default_reasoning_effort.clone(),
                })
                .collect(),
            efforts: vec!["medium".into()],
            error: None,
        };
        let expected = render(
            PermissionMode::Normal,
            &Some(active.clone()),
            &reasoning,
            &summary,
        );
        let catalog = Arc::new(ModelCatalog { models });
        for input in [catalog.clone(), Arc::new((*catalog).clone())] {
            let actual = render_discovered(
                PermissionMode::Normal,
                &active,
                &reasoning,
                input,
                &summary.efforts,
            );
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    #[test]
    fn permission_choices_keep_full_access_canonical_and_legacy_auto_distinct() {
        let summary = SelectionSummary {
            models: vec![],
            efforts: vec![],
            error: None,
        };
        for mode in PermissionMode::SELECTABLE
            .into_iter()
            .chain([PermissionMode::Auto])
        {
            let settings = render(mode, &None, &ReasoningConfig::default(), &summary);
            let SessionSettingControl::Select { value, options } = &settings[0].control else {
                panic!("mode select");
            };
            assert_eq!(value, mode.as_str());
            let values: Vec<_> = options.iter().map(|option| option.value.as_str()).collect();
            assert_eq!(&values[..3], ["plan", "normal", "full_access"]);
            let legacy: &[_] = if mode == PermissionMode::Auto {
                &["auto"]
            } else {
                &[]
            };
            assert_eq!(&values[3..], legacy);
        }
    }
}
