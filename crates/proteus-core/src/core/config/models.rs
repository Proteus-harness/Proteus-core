//! Source-level model names resolve once, before inline role selection.
//! Only the model catalogue and model exports are shared; no child tool or
//! permission configuration is inherited from its parent.
use std::{borrow::Cow, collections::BTreeMap};

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};

use super::{ModelConfig, ProviderProfileConfig};

type SourceModelComponent<'a> = (&'a String, &'a Map<String, Value>, &'a Value);

// Defer shape errors to inheritance: an independent child may never use this section.
fn model_components(
    components: &Map<String, Value>,
) -> impl Iterator<Item = SourceModelComponent<'_>> {
    components.iter().filter_map(|(name, component)| {
        let fields = component.as_object()?;
        Some((name, fields, fields.get("exports")?.get("model")?))
    })
}

pub(super) fn has_model_binding(components: &Map<String, Value>, id: &str) -> bool {
    model_components(components).any(|(_, _, models)| models.get(id).is_some())
}

#[derive(Default)]
struct ModelScope<'a> {
    presets: Cow<'a, BTreeMap<String, ProviderProfileConfig>>,
    selected: Option<String>,
    components: Vec<SourceModelComponent<'a>>,
    settings: Option<&'a Map<String, Value>>,
}

impl ModelScope<'_> {
    fn selected_model(&self) -> Result<Option<ModelConfig>> {
        self.selected
            .as_ref()
            .map(|name| {
                self.presets
                    .get(name)
                    .with_context(|| format!("unknown model alias {name:?}"))?
                    .to_model_config()
            })
            .transpose()
    }
}

pub(super) fn normalize_model_sources(source: &mut Value) -> Result<()> {
    normalize(source, None, false).map(|_| ())
}

fn named_presets(value: Value) -> Result<BTreeMap<String, ProviderProfileConfig>> {
    let Value::Object(entries) = value else {
        anyhow::bail!("models must be an object");
    };
    let mut result = BTreeMap::new();
    for (name, profile) in entries {
        ensure!(!name.trim().is_empty(), "model aliases must not be empty");
        let Value::Object(mut profile) = profile else {
            anyhow::bail!("model alias {name:?} must be an object");
        };
        for key in ["provider", "model"] {
            ensure!(
                profile
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty()),
                "model alias {name:?} must set a nonempty {key}"
            );
        }
        let mut reasoning = match profile.remove("reasoning") {
            Some(Value::Object(value)) => value,
            Some(_) => anyhow::bail!("model reasoning must be an object"),
            None => Map::new(),
        };
        for key in ["effort", "summary", "budget_tokens"] {
            if let Some(value) = profile.remove(key) {
                ensure!(
                    !reasoning.contains_key(key),
                    "model alias {name:?} sets {key} twice"
                );
                reasoning.insert(key.into(), value);
            }
        }
        if !reasoning.is_empty() {
            profile.insert("reasoning".into(), Value::Object(reasoning));
        }
        let profile: ProviderProfileConfig = serde_json::from_value(Value::Object(profile))
            .with_context(|| format!("invalid model alias {name:?}"))?;
        if let Some(effort) = &profile.reasoning.effort {
            ensure!(
                !effort.trim().is_empty(),
                "model alias {name:?} has an empty effort"
            );
        }
        result.insert(name, profile);
    }
    Ok(result)
}

pub(super) fn is_detached_workflow(role: &Value) -> bool {
    role.get("execution").and_then(Value::as_str) == Some("workflow")
}

fn explicit_selection(value: &Value) -> bool {
    value.get("model").is_some_and(|value| !value.is_null())
        || value
            .get("active_provider")
            .is_some_and(|value| !value.is_null())
}

// Keep the borrowed catalogue and bindings local. A parent needs only the
// child's validated selection, never the child scope or serialized defaults.
fn normalize(
    source: &mut Value,
    parent: Option<&ModelScope<'_>>,
    project_role_model: bool,
) -> Result<Option<ModelConfig>> {
    let explicit = explicit_selection(source);
    let object = source.as_object_mut().context("config must be an object")?;
    ensure!(
        !(object.contains_key("model") && object.contains_key("active_provider")),
        "config must choose model or active_provider, not both"
    );
    ensure!(
        !(object.contains_key("models") && object.contains_key("providers")),
        "config must define models or providers, not both"
    );
    let legacy_independent = object.contains_key("providers") && explicit;
    let mut scope = ModelScope::default();
    if let Some(parent) = parent.filter(|_| !legacy_independent) {
        scope.presets = Cow::Borrowed(parent.presets.as_ref());
        scope.selected = parent.selected.clone();
    }
    let local = if let Some(models) = object.remove("models") {
        named_presets(models)?
    } else if let Some(providers) = object.remove("providers") {
        let providers: BTreeMap<String, ProviderProfileConfig> =
            serde_json::from_value(providers).context("invalid providers catalogue")?;
        for name in providers.keys() {
            ensure!(!name.trim().is_empty(), "model aliases must not be empty");
        }
        providers
    } else {
        BTreeMap::new()
    };
    if scope.presets.is_empty() {
        scope.presets = Cow::Owned(local);
    } else if !local.is_empty() {
        // An inheriting child needs its own map only when it adds or shadows an alias.
        scope.presets.to_mut().extend(local);
    }
    if let Some(model) = object.remove("model").filter(|model| !model.is_null()) {
        let name = model.as_str().context("model must be an alias string")?;
        ensure!(!name.trim().is_empty(), "model alias must not be empty");
        scope.selected = Some(name.to_owned());
    } else if object
        .get("active_provider")
        .is_some_and(|value| !value.is_null())
    {
        scope.selected = object["active_provider"].as_str().map(str::to_owned);
    }
    let selected = scope.selected_model()?;
    if let Some(name) = &scope.selected {
        object.insert("active_provider".into(), Value::String(name.clone()));
    }
    if !scope.presets.is_empty() {
        object.insert("providers".into(), serde_json::to_value(&scope.presets)?);
    }
    // Parent transport declarations are shared only when using its catalogue.
    // An explicit legacy child remains a self-contained model configuration.
    if !legacy_independent {
        if let Some(parent) = parent {
            inherit_bindings(object, parent, &scope.presets)?;
        }
    }
    // Borrow only the model bindings while editing the disjoint roles field.
    let mut components = None;
    let mut control = None;
    for (field, value) in object {
        match field.as_str() {
            "components" => components = value.as_object(),
            "module_config" => scope.settings = value.get("model").and_then(Value::as_object),
            "agent_control" => control = value.as_object_mut(),
            _ => {}
        }
    }
    let Some(control) = control.filter(|control| {
        control
            .get("roles")
            .and_then(Value::as_array)
            .is_some_and(|roles| !roles.is_empty())
    }) else {
        return Ok(selected.filter(|_| project_role_model));
    };
    control.insert(
        "model_presets".into(),
        serde_json::to_value(&scope.presets)?,
    );
    control.insert("model_defaults".into(), serde_json::to_value(&selected)?);
    // Do not retain inherited or detached defaults while resolving descendants.
    let selected = selected.filter(|_| project_role_model);
    let roles = control["roles"]
        .as_array_mut()
        .context("agent_control.roles must be an array")?;
    if roles
        .iter()
        .any(|role| role.get("config").is_some_and(Value::is_object))
    {
        scope.components = components.into_iter().flat_map(model_components).collect();
    }
    for role in roles {
        let detached_workflow = is_detached_workflow(role);
        let role = role
            .as_object_mut()
            .context("agent role must be an object")?;
        let choice = role.remove("model");
        ensure!(
            !detached_workflow || choice.as_ref().is_none_or(Value::is_null),
            "detached workflow role must select its model in the child config"
        );
        let role_explicit = choice.as_ref().is_some_and(|value| !value.is_null());
        let role_choice = match choice {
            Some(Value::String(name)) => Some(name),
            Some(Value::Null) | None => None,
            Some(value) => {
                let model: ModelConfig =
                    serde_json::from_value(value).context("invalid explicit agent model")?;
                role.insert("model".into(), serde_json::to_value(model)?);
                None
            }
        };
        if let Some(child) = role.get_mut("config").filter(|config| config.is_object()) {
            let child_explicit = explicit_selection(child);
            ensure!(
                !(role_explicit && child_explicit),
                "agent role must choose model either on the role or in its config"
            );
            if let Some(name) = &role_choice {
                child
                    .as_object_mut()
                    .unwrap()
                    .insert("model".into(), Value::String(name.clone()));
            }
            let project = !detached_workflow && (child_explicit || role_choice.is_some());
            let model = normalize(child, Some(&scope), project)?;
            if project {
                role.insert("model".into(), serde_json::to_value(model)?);
            }
        } else if let Some(name) = role_choice {
            let model = scope
                .presets
                .get(&name)
                .with_context(|| format!("unknown model alias {name:?}"))?
                .to_model_config()?;
            role.insert("model".into(), serde_json::to_value(model)?);
        }
    }
    Ok(selected)
}

fn same_component_launch(left: &Map<String, Value>, right: &Map<String, Value>) -> bool {
    let launch_len =
        |fields: &Map<String, Value>| fields.len() - usize::from(fields.contains_key("exports"));
    launch_len(left) == launch_len(right)
        && left
            .iter()
            .filter(|(name, _)| name.as_str() != "exports")
            .all(|(name, value)| right.get(name) == Some(value))
}

fn inherit_bindings(
    object: &mut Map<String, Value>,
    parent: &ModelScope,
    presets: &BTreeMap<String, ProviderProfileConfig>,
) -> Result<()> {
    let wanted = presets
        .values()
        .map(|profile| profile.provider.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let mut components = match object.remove("components") {
        Some(Value::Object(components)) => components,
        Some(_) => anyhow::bail!("components must be an object"),
        None => Map::new(),
    };
    for &(name, inherited_launch, models) in &parent.components {
        let models = models
            .as_object()
            .context("model exports must be an object")?;
        for (id, export) in models.iter().filter(|(id, _)| wanted.contains(id.as_str())) {
            if has_model_binding(&components, id) {
                continue;
            }
            let target = components.entry(name.clone()).or_insert_with(|| {
                // Never inherit unrelated exports or clone the entire model catalogue.
                let mut launch = Map::new();
                for (key, value) in inherited_launch {
                    let value = if key == "exports" {
                        Value::Object(Map::new())
                    } else {
                        value.clone()
                    };
                    launch.insert(key.clone(), value);
                }
                Value::Object(launch)
            });
            let target = target
                .as_object_mut()
                .context("component must be an object")?;
            ensure!(
                same_component_launch(target, inherited_launch),
                "conflicting model component binding {name:?}"
            );
            let exports = super::json_child(target, "exports")
                .context("component exports must be an object")?;
            super::json_child(exports, "model")
                .context("model exports must be an object")?
                .insert(id.clone(), export.clone());
        }
    }
    if !components.is_empty() {
        object.insert("components".into(), Value::Object(components));
    }
    if let Some(inherited) = parent.settings.filter(|s| !s.is_empty()) {
        let module_config = super::json_child(object, "module_config")
            .context("module_config must be an object")?;
        let settings = super::json_child(module_config, "model")
            .context("model settings must be an object")?;
        for (id, value) in inherited {
            if wanted.contains(id.as_str()) {
                settings.entry(id.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "models_tests.rs"]
mod tests;
