//! Source-owned behavior definitions. A saved catalogue never changes the current selection.
use super::*;
use crate::domain::BehaviorModeDefinition as Mode;

type Definitions = BTreeMap<String, Mode>;

pub(super) fn proposal<'a>(
    config: &AppConfig,
    modes: Option<&'a Definitions>,
    expected: Option<&Definitions>,
) -> Result<Option<&'a Definitions>> {
    if let Some(expected) = expected {
        anyhow::ensure!(
            modes.is_some(),
            "expected_modes requires a mode catalogue replacement"
        );
        anyhow::ensure!(
            expected == &config.modes,
            "behavior modes changed; refresh settings before saving"
        );
    }
    let changed = modes.filter(|modes| **modes != config.modes);
    anyhow::ensure!(
        changed.is_none() || config.behavior_source.writable,
        "behavior modes are inherited; edit their owning source"
    );
    Ok(changed)
}

// Both formats preserve unchanged definitions and edit only named differences.
fn changed_modes<'a>(
    modes: &'a Definitions,
    baseline: Option<&'a Definitions>,
) -> impl Iterator<Item = (&'a String, &'a Mode, Option<&'a Mode>)> {
    modes.iter().filter_map(move |(name, definition)| {
        let old = baseline.and_then(|modes| modes.get(name));
        (old != Some(definition)).then_some((name, definition, old))
    })
}

pub(super) fn json(
    source: &mut serde_json::Map<String, Value>,
    modes: &Definitions,
    baseline: Option<&Definitions>,
) -> Result<()> {
    if baseline == Some(modes) {
        return Ok(());
    }
    if modes.is_empty() {
        source.remove("modes");
        return Ok(());
    }
    let entries = source
        .entry("modes")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("modes must be an object")?;
    entries.retain(|name, _| modes.contains_key(name));
    for (name, definition, _) in changed_modes(modes, baseline) {
        entries.insert(name.clone(), serde_json::to_value(definition)?);
    }
    Ok(())
}

#[derive(PartialEq)]
enum ModeField<'a> {
    Text(&'a str),
    List(&'a [String]),
}

fn mode_fields(
    mode: &crate::domain::BehaviorModeDefinition,
) -> [(&'static str, Option<ModeField<'_>>); 5] {
    use ModeField::{List, Text};
    // Adding a source field must also decide how the TOML editor treats it.
    let crate::domain::BehaviorModeDefinition {
        title,
        instructions,
        tools,
        hooks,
        permission_mode,
    } = mode;
    [
        ("title", title.as_deref().map(Text)),
        ("instructions", instructions.as_deref().map(Text)),
        ("tools", tools.as_deref().map(List)),
        ("hooks", hooks.as_deref().map(List)),
        (
            "permission_mode",
            permission_mode.map(|mode| Text(mode.as_str())),
        ),
    ]
}

pub(super) fn toml(
    source: &mut toml_edit::DocumentMut,
    modes: &Definitions,
    baseline: Option<&Definitions>,
) -> Result<()> {
    if baseline == Some(modes) {
        return Ok(());
    }
    if modes.is_empty() {
        source.remove("modes");
        return Ok(());
    }
    if source.get("modes").is_none() {
        source["modes"] = toml_edit::table();
    }
    let entries = source
        .get_mut("modes")
        .and_then(toml_edit::Item::as_table_like_mut)
        .context("modes must be a table")?;
    let removed = entries
        .iter()
        .filter(|(id, _)| !modes.contains_key(*id))
        .map(|(id, _)| id.to_owned())
        .collect::<Vec<_>>();
    for id in removed {
        entries.remove(&id);
    }
    for (name, definition, old) in changed_modes(modes, baseline) {
        if entries.get(name).is_none() {
            entries.insert(
                name,
                toml_edit::Item::Value(
                    toml_edit::Value::InlineTable(toml_edit::InlineTable::new()),
                ),
            );
        }
        let table = entries
            .get_mut(name)
            .and_then(toml_edit::Item::as_table_like_mut)
            .context("mode definition must be a table")?;
        let empty = Default::default();
        for ((key, next), (_, before)) in mode_fields(definition)
            .into_iter()
            .zip(mode_fields(old.unwrap_or(&empty)))
        {
            if next == before {
                continue;
            }
            let Some(value) = next else {
                table.remove(key);
                continue;
            };
            let next = match value {
                ModeField::Text(text) => toml_edit::value(text),
                ModeField::List(items) => toml_edit::value(
                    items
                        .iter()
                        .map(String::as_str)
                        .collect::<toml_edit::Array>(),
                ),
            };
            super::persistence::assign_toml_field(table, key, next);
        }
    }
    Ok(())
}
