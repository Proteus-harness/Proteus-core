use std::collections::BTreeMap;
use toml_edit::{InlineTable, Item, Table, TableLike};

pub(super) fn string_array(items: &[String]) -> Item {
    toml_edit::value(items.iter().collect::<toml_edit::Array>())
}

// The previous value is about to be replaced; move its formatting rather than copying it.
pub(super) fn assign(table: &mut dyn TableLike, key: &str, mut next: Item) {
    if let (Some(old), Some(next)) = (
        table.get_mut(key).and_then(Item::as_value_mut),
        next.as_value_mut(),
    ) {
        *next.decor_mut() = std::mem::take(old.decor_mut());
    }
    table.insert(key, next);
}

// Keep the original table shape and ordering; only remove names no longer defined.
pub(super) fn retain_catalogue<'a, T>(
    source: &'a mut Table,
    key: &str,
    definitions: &BTreeMap<String, T>,
) -> Option<&'a mut dyn TableLike> {
    if source.get(key).is_none() {
        source[key] = toml_edit::table();
    }
    let item = source.get_mut(key)?;
    if let Item::Table(entries) = item {
        // One stable compaction instead of cloning keys and shifting the
        // remaining rows once per removal. Iteration skipped empty items.
        entries.retain(|id, item| item.is_none() || definitions.contains_key(id));
        return Some(entries);
    }
    let entries = item.as_table_like_mut()?;
    let removed = entries
        .iter()
        .filter(|(id, _)| !definitions.contains_key(*id))
        .map(|(id, _)| id.to_owned())
        .collect::<Vec<_>>();
    for id in removed {
        entries.remove(&id);
    }
    Some(entries)
}

// New children are inline; an existing non-table is an error, not a fresh entry.
pub(super) fn child_table<'a>(
    parent: &'a mut dyn TableLike,
    key: &str,
) -> Option<&'a mut dyn TableLike> {
    if parent.get(key).is_none() {
        parent.insert(key, toml_edit::value(InlineTable::new()));
    }
    parent.get_mut(key)?.as_table_like_mut()
}

/// Ordinary managed sections use an empty table when their old value is not a table.
pub(super) fn ensure_table_shape(document: &mut Table, key: &str) {
    if document.get(key).is_none_or(|item| !item.is_table_like()) {
        document[key] = toml_edit::table();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use toml_edit::DocumentMut;

    #[test]
    fn retain_catalogue_preserves_table_shape_and_survivor_decor() {
        for (original, expected, inline) in [
            (
                "[modes]\n# keep z\n'z' = {} # tail\nold = {}\n# keep a\na = {}\n",
                "[modes]\n# keep z\n'z' = {} # tail\n# keep a\na = {}\n",
                false,
            ),
            (
                "modes = { 'z' = {}, old = {}, a = {} } # tail\n",
                "modes = { 'z' = {}, a = {} } # tail\n",
                true,
            ),
        ] {
            let mut document = original.parse::<DocumentMut>().unwrap();
            let definitions = BTreeMap::from([("a".into(), ()), ("z".into(), ())]);
            let entries = retain_catalogue(document.as_table_mut(), "modes", &definitions).unwrap();
            assert_eq!(
                entries.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                ["z", "a"]
            );
            assert_eq!(document["modes"].is_inline_table(), inline);
            assert_eq!(document.to_string(), expected);
        }
    }
}
