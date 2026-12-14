use std::collections::BTreeMap;

use crate::core::{AssemblyModuleSource, ModuleCatalogEntrySummary, catalog_module_source};

use super::{ModuleSourceTopology, ModuleTopology};

pub(super) fn build_modules(
    catalog_entries: &[ModuleCatalogEntrySummary],
    active_modules: &BTreeMap<String, String>,
    hooks: &[String],
) -> Vec<ModuleTopology> {
    let active = |slot: &str, id: &String| {
        if slot == "hook" {
            hooks.contains(id)
        } else {
            active_modules.get(slot) == Some(id)
        }
    };
    let mut modules = catalog_entries
        .iter()
        .map(|entry| ModuleTopology {
            id: entry.id.clone(),
            slot: entry.slot.clone(),
            active: active(&entry.slot, &entry.id),
            source: entry.topology_source(),
            version: entry.manifest.version.clone(),
            api_version: entry.manifest.api_version.clone(),
            capabilities: entry.manifest.capabilities.clone(),
            description: entry.manifest.description.clone(),
        })
        .collect::<Vec<_>>();
    modules.sort_by(|a, b| (&a.slot, &a.id).cmp(&(&b.slot, &b.id)));

    // A different ID in the same slot does not represent a missing selection.
    for (slot, id) in active_modules {
        if let Err(index) = modules.binary_search_by(|row| (&row.slot, &row.id).cmp(&(slot, id))) {
            modules.insert(
                index,
                ModuleTopology {
                    id: id.clone(),
                    slot: slot.clone(),
                    active: active(slot, id),
                    source: ModuleSourceTopology::Unknown,
                    ..Default::default()
                },
            );
        }
    }
    modules
}

impl ModuleCatalogEntrySummary {
    pub(crate) fn topology_source(&self) -> ModuleSourceTopology {
        match catalog_module_source(self) {
            AssemblyModuleSource::Builtin => ModuleSourceTopology::Builtin,
            AssemblyModuleSource::Process => ModuleSourceTopology::Process,
            AssemblyModuleSource::Config => ModuleSourceTopology::Config,
            AssemblyModuleSource::Unknown => ModuleSourceTopology::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ModuleKind, ModuleManifest};

    #[test]
    fn process_module_is_reported_as_process_source() {
        let entry = ModuleCatalogEntrySummary {
            slot: "tool".to_owned(),
            id: "rg_search".to_owned(),
            manifest: ModuleManifest::process("rg_search", ModuleKind::Tool, "v5", &["process"]),
        };

        assert_eq!(entry.topology_source(), ModuleSourceTopology::Process);
    }

    #[test]
    fn selected_missing_id_is_reported_even_when_its_slot_has_another_module() {
        fn entry(slot: &str, id: &str) -> ModuleCatalogEntrySummary {
            ModuleCatalogEntrySummary {
                slot: slot.to_owned(),
                id: id.to_owned(),
                manifest: ModuleManifest::process(id, ModuleKind::Tool, "v5", &["process"]),
            }
        }
        let catalog = [
            entry("tools", "present"),
            entry("context", "alternate"),
            entry("tools", "present"),
            entry("tools", "inactive"),
            entry("hook", "enabled"),
            entry("hook", "disabled"),
        ];
        let selected = BTreeMap::from([
            ("tools".to_owned(), "present".to_owned()),
            ("context".to_owned(), "missing".to_owned()),
            ("workflow".to_owned(), "present".to_owned()),
        ]);
        let modules = build_modules(&catalog, &selected, &["enabled".to_owned()]);
        let rows = modules
            .iter()
            .map(|module| {
                (
                    module.slot.as_str(),
                    module.id.as_str(),
                    module.active,
                    module.source.kind(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("context", "alternate", false, "process"),
                ("context", "missing", true, "unknown"),
                ("hook", "disabled", false, "process"),
                ("hook", "enabled", true, "process"),
                ("tools", "inactive", false, "process"),
                ("tools", "present", true, "process"),
                ("tools", "present", true, "process"),
                ("workflow", "present", true, "unknown"),
            ]
        );
    }
}
