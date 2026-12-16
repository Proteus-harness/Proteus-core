//! Edits an inline role in its original document, preserving parent/sibling source.
use super::*;

fn role_list_mut(parent: &mut toml_edit::Item) -> Result<&mut toml_edit::Item> {
    parent
        .get_mut("agent_control")
        .and_then(|control| control.get_mut("roles"))
        .context("inline agent source must contain agent_control.roles")
}

pub(super) fn matching_role_indices<'a>(
    roles: &'a toml_edit::Item,
    name: &'a str,
) -> Option<impl Iterator<Item = usize> + 'a> {
    let count = roles
        .as_array_of_tables()
        .map(|roles| roles.len())
        .or_else(|| roles.as_array().map(|roles| roles.len()))?;
    Some((0..count).filter(move |&index| {
        roles
            .get(index)
            .and_then(|role| role.get("name"))
            .and_then(toml_edit::Item::as_str)
            == Some(name)
    }))
}

fn role_mut<'a>(parent: &'a mut toml_edit::Item, name: &str) -> Result<&'a mut toml_edit::Item> {
    let roles = role_list_mut(parent)?;
    let index = {
        let mut matches =
            matching_role_indices(roles, name).context("agent_control.roles must be an array")?;
        let index = matches
            .next()
            .with_context(|| format!("inline agent role is unavailable: {name}"))?;
        anyhow::ensure!(
            matches.next().is_none(),
            "duplicate inline agent role: {name}"
        );
        index
    };
    Ok(roles.get_mut(index).expect("located role"))
}

fn role_config_mut(role: &mut toml_edit::Item) -> Result<&mut toml_edit::Item> {
    role.get_mut("config")
        .filter(|config| config.is_table_like())
        .context("inline agent role must contain a config object")
}

pub(super) fn edit_toml_document(
    document: &mut toml_edit::DocumentMut,
    selection: &[String],
    choice_changed: bool,
    edit: impl FnOnce(&mut toml_edit::Table) -> Result<()>,
) -> Result<()> {
    let Some((name, parents)) = selection.split_last() else {
        return edit(document.as_table_mut());
    };
    let mut parent = document.as_item_mut();
    for ancestor in parents {
        parent = role_config_mut(role_mut(parent, ancestor)?)?;
    }
    let role = role_mut(parent, name)?;
    let config = role_config_mut(role)?;
    let move_role_choice =
        choice_changed && config.get("model").is_none() && config.get("active_provider").is_none();
    if let Some(table) = config.as_table_mut() {
        edit(table)?;
    } else {
        // The writers create nested tables and arrays of tables. Only a
        // compact inline role needs conversion to a regular table and back.
        let mut table = std::mem::take(config)
            .into_table()
            .map_err(|_| anyhow!("inline agent config must be a table"))?;
        edit(&mut table)?;
        *config = toml_edit::Item::Value(toml_edit::Value::InlineTable(table.into_inline_table()));
    }
    if move_role_choice {
        role.as_table_like_mut()
            .context("inline agent role must be an object")?
            .remove("model");
    }
    // Newly inserted tables have no original position. Bind them to their
    // parent entry before printing, or they can attach to the next sibling.
    order_table_positions(document.as_table_mut(), &mut 0);
    Ok(())
}

fn order_table_positions(table: &mut toml_edit::Table, next: &mut usize) {
    table.set_position(*next);
    *next += 1;
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(table) => order_table_positions(table, next),
            toml_edit::Item::ArrayOfTables(tables) => {
                for table in tables.iter_mut() {
                    order_table_positions(table, next);
                }
            }
            _ => {}
        }
    }
}

/// A loaded AppConfig stores stable references, not the original inline bodies.
/// Losing the source must not silently replace those bodies with runtime refs.
pub(super) fn ensure_bootstrap_has_no_inline_references(config: &AppConfig) -> Result<()> {
    for role in &config.agent_control.roles {
        anyhow::ensure!(
            crate::core::config_selection(Path::new(&role.config))?.is_empty(),
            "cannot recreate an inline-agent config after its source was removed"
        );
    }
    Ok(())
}
