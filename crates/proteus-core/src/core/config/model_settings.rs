//! Small source metadata for editing model presets without guessing aliases
//! from their resolved values. Runtime configurations retain no source document.
use super::*;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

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

#[derive(Clone, Copy)]
pub(crate) enum RoleTargetError {
    MissingRole,
    MissingConfig,
    NotAnObject,
}

impl RoleTargetError {
    fn preview_error(self) -> anyhow::Error {
        anyhow::Error::msg(match self {
            Self::MissingRole => "model role source is unavailable",
            Self::MissingConfig => "inline config is unavailable",
            Self::NotAnObject => "model role must be an object",
        })
    }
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

fn profile_model_choice(source: &Value) -> Option<&Value> {
    source
        .get("model")
        .or_else(|| source.get("active_provider"))
        .filter(|v| !v.is_null())
}

fn catalogue(source: &Value) -> Option<&Map<String, Value>> {
    source
        .get("models")
        .or_else(|| source.get("providers"))
        .and_then(Value::as_object)
}

// The second observation of the physical profile is ownership evidence,
// not another document to edit. Keep no model bodies or selected aliases.
pub(super) struct LocalSettings {
    pub(super) includes: bool,
    pub(super) modes: Option<Value>,
    catalogue: Option<BTreeSet<String>>,
    legacy_key_shadowed: bool,
    roles: BTreeMap<String, Result<(), RoleTargetError>>,
}

fn valid_target(provider: Option<&str>, model: Option<&str>) -> bool {
    [provider, model]
        .into_iter()
        .all(|value| value.is_some_and(|value| !value.trim().is_empty()))
}

impl LocalSettings {
    pub(super) fn capture(source: &mut Value) -> Self {
        let models = source.get("models").and_then(Value::as_object);
        let providers = source.get("providers").and_then(Value::as_object);
        let catalogue = models
            .or(providers)
            .into_iter()
            .flatten()
            .map(|(name, row)| {
                valid_target(
                    row.get("provider").and_then(Value::as_str),
                    row.get("model").and_then(Value::as_str),
                )
                .then(|| name.clone())
            })
            .collect();
        let legacy_key_shadowed = models.is_some() && providers.is_some();
        let mut roles = BTreeMap::new();
        for role in source_roles(source).into_iter().flatten() {
            if let Some(name) = role.get("name").and_then(Value::as_str) {
                roles
                    .entry(name.to_owned())
                    .or_insert_with(|| match role.get("config") {
                        None => Err(RoleTargetError::MissingConfig),
                        Some(config) if config.is_object() => Ok(()),
                        Some(_) => Err(RoleTargetError::NotAnObject),
                    });
            }
        }
        Self {
            includes: source.get("include").is_some(),
            modes: source.get_mut("modes").map(Value::take),
            catalogue,
            legacy_key_shadowed,
            roles,
        }
    }

    fn owns_catalogue<'a>(
        &self,
        aliases: impl ExactSizeIterator<Item = &'a String>,
        replacement: Option<&BTreeMap<String, ProviderProfileConfig>>,
    ) -> bool {
        if self.includes {
            return false;
        }
        // Replacement writes providers if present, but ownership still
        // reads models first when the two keys coexist.
        if let Some(presets) = replacement.filter(|_| !self.legacy_key_shadowed) {
            return aliases.len() == presets.len()
                && aliases.into_iter().all(|alias| {
                    presets.get(alias).is_some_and(|model| {
                        valid_target(Some(&model.provider), Some(&model.model))
                    })
                });
        }
        self.catalogue.as_ref().is_some_and(|keys| {
            keys.len() == aliases.len() && aliases.into_iter().all(|alias| keys.contains(alias))
        })
    }

    fn child_target_error(&self, name: &str) -> Option<RoleTargetError> {
        self.roles
            .get(name)
            .copied()
            .unwrap_or(Err(RoleTargetError::MissingRole))
            .err()
    }
}

// A role name selects its first declaration. Keep source order intact and
// borrow names only for this operation, without a permanent second catalogue.
fn role_lookup<'a, T>(
    rows: &'a [T],
    lookups: usize,
    name: impl Fn(&'a T) -> Option<&'a str>,
) -> impl Fn(&str) -> Option<&'a T> {
    // Single edits and the stock one/two-role profiles need no index.
    let index = (lookups > 1 && rows.len() > 2).then(|| {
        let mut first = BTreeMap::new();
        for row in rows {
            if let Some(name) = name(row) {
                first.entry(name).or_insert(row);
            }
        }
        first
    });
    move |wanted| match &index {
        Some(first) => first.get(wanted).copied(),
        None => rows.iter().find(|row| name(row) == Some(wanted)),
    }
}

impl ModelSourceMetadata {
    pub(crate) fn role_lookup<'a>(
        &'a self,
        lookups: usize,
    ) -> impl Fn(&str) -> Option<&'a SourceModelRole> {
        role_lookup(&self.roles, lookups, |role| Some(&role.name))
    }

    /// Capture the spelling, owner and write target before normalization
    /// resolves aliases and replaces inline configurations with references.
    pub(super) fn capture_roles(merged: &Value, local: Option<&LocalSettings>) -> Self {
        let roles = source_roles(merged)
            .into_iter()
            .flatten()
            .map(|role| {
                let name = role
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let owned = local.is_some_and(|local| local.roles.contains_key(&name));
                let child = role.get("config").filter(|v| v.is_object());
                let external = child.is_none();
                let own_catalogue = child.and_then(catalogue).is_some();
                let role_choice = role.get("model").filter(|v| !v.is_null());
                let child_choice = child.and_then(profile_model_choice);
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
        local: Option<&LocalSettings>,
        aliases: impl ExactSizeIterator<Item = &'a String>,
        replacement: Option<&BTreeMap<String, ProviderProfileConfig>>,
    ) -> Self {
        self.catalogue_writable =
            local.is_some_and(|source| source.owns_catalogue(aliases, replacement));
        self
    }

    pub(super) fn apply(
        &self,
        source: &mut Value,
        local: Option<&LocalSettings>,
        edits: &ModelSourceEdits,
    ) -> Result<()> {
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
        let role = self.role_lookup(edits.roles.len());
        let mut local_error = None;
        for (name, choice) in &edits.roles {
            let info = role(name).with_context(|| format!("unknown model role {name:?}"))?;
            anyhow::ensure!(
                info.editable,
                "model role {name:?} is read-only: {}",
                info.description
            );
            info.write_json_choice(object, choice.as_deref())
                .map_err(RoleTargetError::preview_error)?;
            if info.child_choice && local_error.is_none() {
                local_error = local.and_then(|local| local.child_target_error(name));
            }
        }
        // Merged-document errors take precedence over stale local targets.
        // An editable outer target already proves that the named local row exists.
        if let Some(error) = local_error {
            return Err(error.preview_error());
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

/// The selected child's omitted choice is inheritance, not its resolved boot
/// alias. A role-level string is an exact choice; a full model object is opaque.
pub(super) fn source_choice(
    source: &mut Value,
    selection: &[String],
) -> Result<(Option<String>, bool)> {
    let describe = |value: &Value| (value.as_str().map(str::to_owned), value.is_string());
    let choice = if let Some((name, parents)) = selection.split_last() {
        let parent = super::selected_config_value_mut(source, parents)?;
        let role = super::reference::selected_role_mut(parent, name)?;
        profile_model_choice(super::reference::inline_config_mut(role, name)?)
            .map(describe)
            .or_else(|| role.get("model").filter(|v| !v.is_null()).map(describe))
    } else {
        profile_model_choice(source).map(describe)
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
        let local = LocalSettings::capture(&mut source.clone());
        let root = ModelSourceMetadata::capture_roles(&source, Some(&local));
        assert_eq!(root.roles.len(), 1);
        assert_eq!(root.roles[0].model.as_deref(), Some("one"));
        assert!(root.roles[0].editable && root.roles[0].child_choice);
        assert!(local.roles["child"].is_ok());
        assert!(!local.roles.contains_key("leaf"));

        let child = selected_config_value_mut(&mut source, &["child".into()]).unwrap();
        let local = LocalSettings::capture(&mut child.clone());
        let selected = ModelSourceMetadata::capture_roles(child, Some(&local));
        assert_eq!(selected.roles.len(), 1);
        assert_eq!(selected.roles[0].model.as_deref(), Some("two"));
    }
}
