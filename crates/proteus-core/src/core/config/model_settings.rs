//! Small source metadata for editing model presets without guessing aliases
//! from their resolved values. Runtime configurations retain no source document.
use super::*;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Default)]
pub struct ModelSourceMetadata {
    pub catalogue_writable: bool,
    pub roles: Vec<SourceModelRole>,
    /// None means no source metadata (programmatically constructed config).
    pub choice: Option<Option<String>>,
    pub resolved_choice: Option<String>,
    pub choice_writable: bool,
}

#[derive(Debug, Clone)]
pub struct SourceModelRole {
    pub name: String,
    pub model: Option<String>,
    pub editable: bool,
    pub description: String,
    pub(crate) child_choice: bool,
}

pub(crate) enum RoleTargetError {
    MissingRole,
    MissingConfig,
    NotAnObject,
}

impl SourceModelRole {
    // Preview and persistence both write at the address recorded by the source.
    pub(crate) fn write_json_choice(
        &self,
        source: &mut Map<String, Value>,
        choice: Option<&str>,
    ) -> Result<(), RoleTargetError> {
        let role = source
            .get_mut("agent_control")
            .and_then(|control| control.get_mut("roles"))
            .and_then(Value::as_array_mut)
            .and_then(|roles| {
                roles.iter_mut().find(|role| {
                    role.get("name").and_then(Value::as_str) == Some(self.name.as_str())
                })
            })
            .ok_or(RoleTargetError::MissingRole)?;
        let target = if self.child_choice {
            role.get_mut("config")
                .ok_or(RoleTargetError::MissingConfig)?
        } else {
            role
        };
        let target = target.as_object_mut().ok_or(RoleTargetError::NotAnObject)?;
        target.remove("active_provider");
        if let Some(alias) = choice {
            target.insert("model".into(), Value::String(alias.to_owned()));
        } else {
            target.remove("model");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ModelSourceEdits {
    pub selected: Option<Option<String>>,
    pub presets: Option<BTreeMap<String, ProviderProfileConfig>>,
    pub roles: BTreeMap<String, Option<String>>,
}

fn catalogue(source: &Value) -> Option<&Map<String, Value>> {
    source
        .get("models")
        .or_else(|| source.get("providers"))
        .and_then(Value::as_object)
}

fn owns_catalogue<'a>(source: &Value, aliases: impl ExactSizeIterator<Item = &'a String>) -> bool {
    if source.get("include").is_some() {
        return false;
    }
    let Some(entries) = catalogue(source) else {
        return aliases.len() == 0;
    };
    if entries.len() != aliases.len() {
        return false;
    }
    entries
        .iter()
        .zip(aliases)
        .all(|((name, entry), expected)| {
            // Sorted maps agree in lockstep. In insertion-ordered JSON a key may
            // occur at another position; every resolved alias must still be local.
            (name == expected || entries.contains_key(expected))
                && ["provider", "model"].into_iter().all(|key| {
                    entry
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty())
                })
        })
}

impl ModelSourceMetadata {
    /// Capture the spelling, owner and write target before normalization
    /// resolves aliases and replaces inline configurations with references.
    pub(super) fn capture_roles(merged: &Value, local: Option<&Value>) -> Self {
        let local_roles = local.and_then(source_roles);
        let roles = source_roles(merged)
            .into_iter()
            .flatten()
            .map(|role| {
                let name = role
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let owned = local_roles.is_some_and(|roles| {
                    roles.iter().any(|local| {
                        local.get("name").and_then(Value::as_str) == Some(name.as_str())
                    })
                });
                let child = role.get("config").filter(|v| v.is_object());
                let external = child.is_none();
                let own_catalogue = child.and_then(catalogue).is_some();
                let role_choice = role.get("model").filter(|v| !v.is_null());
                let child_choice = child
                    .and_then(|v| v.get("model").or_else(|| v.get("active_provider")))
                    .filter(|v| !v.is_null());
                let choice = role_choice.or(child_choice);
                let complex = choice.is_some_and(|v| !v.is_string());
                let editable = owned && !external && !own_catalogue && !complex;
                let description = if !owned {
                    "Настройка роли унаследована из другого файла."
                } else if external {
                    "Роль использует отдельный конфиг; настройте её модель в этом файле."
                } else if own_catalogue {
                    "У роли собственный каталог моделей; настройте его в конфиге роли."
                } else if complex {
                    "У роли собственное полное определение модели."
                } else {
                    "Без явного выбора роль наследует текущую модель и effort родителя."
                }
                .to_owned();
                SourceModelRole {
                    name,
                    model: choice.and_then(Value::as_str).map(str::to_owned),
                    editable,
                    description,
                    // A workflow has no outer model field, even on the first edit
                    // or after clearing an earlier choice.
                    child_choice: role_choice.is_none()
                        && (child_choice.is_some()
                            || (editable && super::models::is_detached_workflow(role))),
                }
            })
            .collect();
        Self {
            roles,
            choice_writable: true,
            ..Self::default()
        }
    }

    /// Only the resolved alias set tells us whether the local file owns it all.
    pub(super) fn with_catalogue<'a>(
        mut self,
        local: Option<&Value>,
        aliases: impl ExactSizeIterator<Item = &'a String>,
    ) -> Self {
        self.catalogue_writable = local.is_some_and(|source| owns_catalogue(source, aliases));
        self
    }

    pub(crate) fn apply(&self, source: &mut Value, edits: &ModelSourceEdits) -> Result<()> {
        let object = source.as_object_mut().context("config must be an object")?;
        if let Some(presets) = &edits.presets {
            anyhow::ensure!(
                self.catalogue_writable,
                "model catalogue is inherited; edit its owning source"
            );
            let key = if object.contains_key("providers") {
                "providers"
            } else {
                "models"
            };
            object.insert(key.into(), serde_json::to_value(presets)?);
        }
        if let Some(selected) = &edits.selected {
            if let Some(selected) = selected {
                anyhow::ensure!(!selected.trim().is_empty(), "model alias must not be empty");
                let key = if object.contains_key("active_provider") {
                    "active_provider"
                } else {
                    "model"
                };
                object.insert(key.into(), Value::String(selected.clone()));
            } else {
                object.remove("model");
                object.remove("active_provider");
            }
        }
        for (name, choice) in &edits.roles {
            let info = self
                .roles
                .iter()
                .find(|r| &r.name == name)
                .with_context(|| format!("unknown model role {name:?}"))?;
            anyhow::ensure!(
                info.editable,
                "model role {name:?} is read-only: {}",
                info.description
            );
            info.write_json_choice(object, choice.as_deref())
                .map_err(|error| {
                    anyhow::Error::msg(match error {
                        RoleTargetError::MissingRole => "model role source is unavailable",
                        RoleTargetError::MissingConfig => "inline config is unavailable",
                        RoleTargetError::NotAnObject => "model role must be an object",
                    })
                })?;
        }
        Ok(())
    }
}

impl AppConfig {
    /// Preview and JSON persistence must hand off the same role-level choice
    /// when the selected child replaces it or returns to inheritance.
    pub(crate) fn model_edit_target<'a>(
        source: &'a mut Value,
        selection: &[String],
        change_choice: bool,
    ) -> Result<&'a mut Value> {
        let Some((name, parents)) = selection.split_last() else {
            return Ok(source);
        };
        let parent = super::selected_config_value_mut(source, parents)?;
        let role = super::reference::selected_role_mut(parent, name)?;
        if change_choice && role.get("model").is_some_and(Value::is_string) {
            role.as_object_mut()
                .context("inline role must be an object")?
                .remove("model");
        }
        super::reference::inline_config_mut(role, name)
    }
}

fn source_roles(source: &Value) -> Option<&[Value]> {
    source
        .get("agent_control")?
        .get("roles")?
        .as_array()
        .map(Vec::as_slice)
}

/// Keep only the file-local evidence needed for edits. Direct roles need a
/// name and an inline target, never a second copy of their model catalogues.
pub(super) fn take_local_source(source: &mut Value) -> Value {
    let mut local = Value::Object(Map::new());
    for key in ["model", "active_provider", "include", "modes"] {
        if let Some(value) = source.get_mut(key) {
            local[key] = value.take();
        }
    }
    for key in ["models", "providers"] {
        if let Some(entries) = source.get_mut(key).and_then(Value::as_object_mut) {
            for preset in entries.values_mut().filter_map(Value::as_object_mut) {
                preset.retain(|key, _| matches!(key.as_str(), "provider" | "model"));
            }
            local[key] = Value::Object(std::mem::take(entries));
        }
    }
    if let Some(roles) = source
        .pointer_mut("/agent_control/roles")
        .and_then(Value::as_array_mut)
    {
        for role in roles.iter_mut().filter_map(Value::as_object_mut) {
            role.retain(|key, _| matches!(key.as_str(), "name" | "config"));
            if let Some(child) = role.get_mut("config") {
                *child = if child.is_object() {
                    Value::Object(Map::new())
                } else {
                    Value::Null
                };
            }
        }
        local["agent_control"]["roles"] = Value::Array(std::mem::take(roles));
    }
    local
}

/// The selected child's omitted choice is inheritance, not its resolved boot
/// alias. A role-level string is an exact choice; a full model object is opaque.
pub(super) fn source_choice(
    source: &mut Value,
    selection: &[String],
) -> Result<(Option<String>, bool)> {
    let declared = |profile: &Value| {
        profile
            .get("model")
            .or_else(|| profile.get("active_provider"))
            .and_then(describe)
    };
    fn describe(value: &Value) -> Option<(Option<String>, bool)> {
        (!value.is_null()).then(|| (value.as_str().map(str::to_owned), value.is_string()))
    }

    let choice = if let Some((name, parents)) = selection.split_last() {
        let parent = super::selected_config_value_mut(source, parents)?;
        let role = super::reference::selected_role_mut(parent, name)?;
        declared(super::reference::inline_config_mut(role, name)?)
            .or_else(|| role.get("model").and_then(describe))
    } else {
        declared(source)
    };
    Ok(choice.unwrap_or((None, true)))
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn projecting_a_child_is_separate_from_projecting_its_parent() {
        let mut source = serde_json::json!({"agent_control": {"roles": [
            {"name": "child", "config": {"model": "one", "agent_control": {"roles": [
                {"name": "leaf", "config": {"model": "two"}}
            ]}}}
        ]}});
        let local = take_local_source(&mut source.clone());
        let root = ModelSourceMetadata::capture_roles(&source, Some(&local));
        assert_eq!(root.roles.len(), 1);
        assert_eq!(root.roles[0].model.as_deref(), Some("one"));
        assert!(root.roles[0].editable && root.roles[0].child_choice);
        assert_eq!(
            local["agent_control"]["roles"][0]["config"],
            serde_json::json!({})
        );

        let child = selected_config_value_mut(&mut source, &["child".into()]).unwrap();
        let selected = ModelSourceMetadata::capture_roles(child, Some(child));
        assert_eq!(selected.roles.len(), 1);
        assert_eq!(selected.roles[0].model.as_deref(), Some("two"));
    }
}
