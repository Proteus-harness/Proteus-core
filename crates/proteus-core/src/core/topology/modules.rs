use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::{
    core::{
        AssemblyModuleSource, ModuleCatalogEntrySummary, catalog_module_source,
        core_slots::CORE_SLOT_DESCRIPTORS,
    },
    domain::ModuleKind,
};

use super::{ModuleSourceTopology, ModuleTopology, SlotTopology, slots::build_slots};

pub(super) fn build_catalog_views(
    catalog_entries: &[ModuleCatalogEntrySummary],
    active_modules: &BTreeMap<String, String>,
    hooks: &[String],
) -> (Vec<SlotTopology>, Vec<ModuleTopology>) {
    let mut known_slots = CORE_SLOT_DESCRIPTORS
        .iter()
        .map(|descriptor| descriptor.kind.as_str())
        .collect::<BTreeSet<_>>();
    let active_hooks: HashSet<_> = hooks.iter().collect();
    let active = |slot: &str, id: &String| {
        if slot == "hook" {
            active_hooks.contains(id)
        } else {
            active_modules.get(slot) == Some(id)
        }
    };
    let mut modules = catalog_entries
        .iter()
        .map(|entry| {
            if entry.slot != ModuleKind::Tool.as_str() {
                known_slots.insert(entry.slot.as_str());
            }
            entry.diagnostic_row(active(&entry.slot, &entry.id))
        })
        .collect::<Vec<_>>();
    modules.sort_by(|a, b| (&a.slot, &a.id).cmp(&(&b.slot, &b.id)));

    // A different ID in the same slot does not represent a missing selection.
    for (slot, id) in active_modules {
        if let Err(index) = modules.binary_search_by(|row| (&row.slot, &row.id).cmp(&(slot, id))) {
            modules.insert(index, missing_catalog_module(slot, id, active(slot, id)));
        }
    }
    // A selected missing implementation is useful as a module diagnostic,
    // but it doesn't declare a slot that wasn't present in the catalog.
    (build_slots(known_slots, active_modules), modules)
}

pub(crate) fn missing_catalog_module(slot: &str, id: &str, active: bool) -> ModuleTopology {
    ModuleTopology {
        id: id.to_owned(),
        slot: slot.to_owned(),
        active,
        source: ModuleSourceTopology::Unknown,
        ..Default::default()
    }
}

impl ModuleCatalogEntrySummary {
    pub(crate) fn diagnostic_row(&self, active: bool) -> ModuleTopology {
        ModuleTopology {
            id: self.id.clone(),
            slot: self.slot.clone(),
            active,
            source: self.topology_source(),
            version: self.manifest.version.clone(),
            api_version: self.manifest.api_version.clone(),
            capabilities: self.manifest.capabilities.clone(),
            description: self.manifest.description.clone(),
        }
    }

    fn topology_source(&self) -> ModuleSourceTopology {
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
            ("absent-slot".to_owned(), "ghost".to_owned()),
        ]);
        let (slots, modules) = build_catalog_views(&catalog, &selected, &["enabled".to_owned()]);
        assert!(slots.iter().all(|slot| slot.id != "absent-slot"));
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
                ("absent-slot", "ghost", true, "unknown"),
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
