use std::collections::{BTreeMap, BTreeSet};

use crate::core::{AssemblyModuleSource, ModuleCatalogEntrySummary, catalog_module_source};

use super::{ModuleSourceTopology, ModuleTopology};

pub(super) fn build_modules(
    catalog_entries: &[ModuleCatalogEntrySummary],
    active_modules: &BTreeMap<String, String>,
) -> Vec<ModuleTopology> {
    let mut represented = BTreeSet::new();
    let mut modules = catalog_entries
        .iter()
        .map(|entry| {
            let active = active_modules
                .get(&entry.slot)
                .is_some_and(|id| id == &entry.id);
            if active {
                represented.insert(entry.slot.as_str());
            }
            ModuleTopology {
                id: entry.id.clone(),
                slot: entry.slot.clone(),
                active,
                source: entry.topology_source(),
                version: entry.manifest.version.clone(),
                api_version: entry.manifest.api_version.clone(),
                capabilities: entry.manifest.capabilities.clone(),
                description: entry.manifest.description.clone(),
            }
        })
        .collect::<Vec<_>>();

    // Keep only the selected slots that have a matching catalog row, not a
    // second copy of every catalog identity. A different ID in the same slot
    // still needs a placeholder for the selected, missing module.
    for (slot, id) in active_modules {
        if !represented.contains(slot.as_str()) {
            modules.push(ModuleTopology {
                id: id.clone(),
                slot: slot.clone(),
                active: true,
                source: ModuleSourceTopology::Unknown,
                version: String::new(),
                api_version: String::new(),
                capabilities: Vec::new(),
                description: None,
            });
        }
    }

    modules.sort_by(|left, right| {
        left.slot
            .cmp(&right.slot)
            .then_with(|| left.id.cmp(&right.id))
    });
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
        ];
        let selected = BTreeMap::from([
            ("tools".to_owned(), "present".to_owned()),
            ("context".to_owned(), "missing".to_owned()),
            ("workflow".to_owned(), "present".to_owned()),
        ]);
        let modules = build_modules(&catalog, &selected);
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
                ("tools", "inactive", false, "process"),
                ("tools", "present", true, "process"),
                ("tools", "present", true, "process"),
                ("workflow", "present", true, "unknown"),
            ]
        );
    }
}
