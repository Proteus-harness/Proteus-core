//! Preserve unrelated model tables, field decorations and exact role references.
use super::super::toml_fields;
use super::*;

pub(in crate::app_server::config_builder) fn toml_roles<'a>(
    document: &mut toml_edit::Table,
    edits: impl Iterator<Item = (&'a SourceModelRole, Option<&'a str>)>,
) -> Result<()> {
    for (role, choice) in edits {
        let entries = document
            .get_mut("agent_control")
            .and_then(|v| v.get_mut("roles"))
            .context("agent role source is unavailable")?;
        let index = inline_source::matching_role_indices(entries, &role.name)
            .context("agent roles must be an array")?
            .next()
            .context("agent role source is unavailable")?;
        let entry = entries.get_mut(index).unwrap();
        let target = if role.child_choice {
            entry
                .get_mut("config")
                .context("inline config source is unavailable")?
        } else {
            entry
        };
        let target = target
            .as_table_like_mut()
            .context("agent role must be an object")?;
        target.remove("active_provider");
        match choice {
            Some(alias) => {
                target.insert("model", toml_edit::value(alias));
            }
            None => {
                target.remove("model");
            }
        }
    }
    Ok(())
}

pub(in crate::app_server::config_builder) fn json_roles<'a>(
    source: &mut serde_json::Map<String, Value>,
    edits: impl Iterator<Item = (&'a SourceModelRole, Option<&'a str>)>,
) -> Result<()> {
    use crate::core::RoleTargetError;
    for (role, choice) in edits {
        role.write_json_choice(source, choice).map_err(|error| {
            anyhow::Error::msg(match error {
                RoleTargetError::MissingRole => "agent role source is unavailable",
                RoleTargetError::MissingConfig => "inline config source is unavailable",
                RoleTargetError::NotAnObject => "agent role must be an object",
            })
        })?;
    }
    Ok(())
}

fn assign_optional(table: &mut dyn toml_edit::TableLike, key: &str, item: Option<toml_edit::Item>) {
    match item {
        Some(item) => toml_fields::assign(table, key, item),
        None => {
            table.remove(key);
        }
    }
}

// Select changed top-level fields once; the source writers only encode them.
enum PresetValue<'a> {
    Text(&'a str),
    Flag(bool),
    Choices(&'a [String]),
}

fn changed_preset_fields<'a>(
    old: Option<&ProviderProfileConfig>,
    preset: &'a ProviderProfileConfig,
) -> impl Iterator<Item = (&'static str, PresetValue<'a>)> {
    [
        old.is_none_or(|old| old.provider != preset.provider)
            .then_some(("provider", PresetValue::Text(&preset.provider))),
        old.is_none_or(|old| old.model != preset.model)
            .then_some(("model", PresetValue::Text(&preset.model))),
        old.is_none_or(|old| old.stream != preset.stream)
            .then_some(("stream", PresetValue::Flag(preset.stream))),
        old.is_none_or(|old| old.reasoning_efforts != preset.reasoning_efforts)
            .then_some((
                "reasoning_efforts",
                PresetValue::Choices(&preset.reasoning_efforts),
            )),
    ]
    .into_iter()
    .flatten()
}

fn changed_presets<'a>(
    presets: &'a BTreeMap<String, ProviderProfileConfig>,
    before: Option<&'a AppConfig>,
) -> impl Iterator<
    Item = (
        &'a String,
        &'a ProviderProfileConfig,
        Option<&'a ProviderProfileConfig>,
    ),
> {
    presets.iter().filter_map(move |(name, preset)| {
        let old = before.and_then(|config| config.providers.get(name));
        (old != Some(preset)).then_some((name, preset, old))
    })
}

const REASONING_KEYS: [&str; 3] = ["effort", "summary", "budget_tokens"];

fn write_reasoning_at_root(
    historically_flat: bool,
    root_has_key: bool,
    nested_has_key: impl FnOnce() -> bool,
) -> bool {
    root_has_key || (historically_flat && !nested_has_key())
}

// Omit unchanged fields; a yielded None removes a field from its authored location.
fn changed_reasoning_fields<V>(
    old: Option<&ProviderProfileConfig>,
    preset: &ProviderProfileConfig,
) -> impl Iterator<Item = (&'static str, Option<V>)>
where
    V: From<String> + From<bool> + From<i64>,
{
    let old = old.map(|p| &p.reasoning);
    let next = &preset.reasoning;
    [
        old.is_none_or(|old| old.effort != next.effort)
            .then(|| ("effort", next.effort.clone().map(V::from))),
        old.is_none_or(|old| old.summary != next.summary)
            .then(|| ("summary", Some(V::from(next.summary)))),
        old.is_none_or(|old| old.budget_tokens != next.budget_tokens)
            .then(|| {
                (
                    "budget_tokens",
                    next.budget_tokens.map(|v| V::from(i64::from(v))),
                )
            }),
    ]
    .into_iter()
    .flatten()
}

pub(in crate::app_server::config_builder) fn toml_presets(
    document: &mut toml_edit::Table,
    key: &str,
    presets: &BTreeMap<String, ProviderProfileConfig>,
    baseline: Option<&AppConfig>,
) -> Result<()> {
    let entries = toml_fields::retain_catalogue(document, key, presets)
        .context("model catalogue must be a table")?;
    for (name, preset, old) in changed_presets(presets, baseline) {
        let table =
            toml_fields::child_table(entries, name).context("model preset must be a table")?;
        for (key, field) in changed_preset_fields(old, preset) {
            let item = match field {
                PresetValue::Text(value) => toml_edit::value(value),
                PresetValue::Flag(value) => toml_edit::value(value),
                PresetValue::Choices(values) => toml_fields::string_array(values),
            };
            toml_fields::assign(table, key, item);
        }
        let flat = REASONING_KEYS.iter().any(|key| table.contains_key(key));
        for (key, item) in changed_reasoning_fields::<toml_edit::Item>(old, preset) {
            if write_reasoning_at_root(flat, table.contains_key(key), || {
                table
                    .get("reasoning")
                    .and_then(|item| item.get(key))
                    .is_some()
            }) {
                assign_optional(table, key, item);
            } else {
                let nested = toml_fields::child_table(table, "reasoning")
                    .context("model reasoning must be a table")?;
                assign_optional(nested, key, item);
            }
        }
    }
    Ok(())
}

pub(in crate::app_server::config_builder) fn json_presets(
    source: &mut serde_json::Map<String, Value>,
    key: &str,
    presets: &BTreeMap<String, ProviderProfileConfig>,
    baseline: Option<&AppConfig>,
) -> Result<()> {
    let entries = json_child(source, key).context("model catalogue must be an object")?;
    entries.retain(|name, _| presets.contains_key(name));
    for (name, preset, old) in changed_presets(presets, baseline) {
        if old.is_none() || !entries.contains_key(name) {
            entries.insert(name.clone(), serde_json::to_value(preset)?);
            continue;
        }
        let fields = entries
            .get_mut(name)
            .and_then(Value::as_object_mut)
            .context("model preset must be an object")?;
        for (key, field) in changed_preset_fields(old, preset) {
            let value = match field {
                PresetValue::Text(value) => Value::String(value.to_owned()),
                PresetValue::Flag(value) => Value::Bool(value),
                PresetValue::Choices(values) => serde_json::to_value(values)?,
            };
            fields.insert(key.into(), value);
        }
        let flat = REASONING_KEYS.iter().any(|key| fields.contains_key(*key));
        for (key, value) in changed_reasoning_fields::<Value>(old, preset) {
            let target = if write_reasoning_at_root(flat, fields.contains_key(key), || {
                fields
                    .get("reasoning")
                    .and_then(Value::as_object)
                    .is_some_and(|table| table.contains_key(key))
            }) {
                &mut *fields
            } else {
                json_child(fields, "reasoning").context("model reasoning must be an object")?
            };
            match value {
                Some(value) => {
                    target.insert(key.into(), value);
                }
                None => {
                    target.remove(key);
                }
            }
        }
    }
    Ok(())
}
