use std::collections::{BTreeMap, BTreeSet};

use crate::core::core_slots::core_slot_descriptor_by_id;

use super::SlotTopology;

pub(super) fn build_slots(
    slot_ids: BTreeSet<&str>,
    active_modules: &BTreeMap<String, String>,
) -> Vec<SlotTopology> {
    let mut slots = slot_ids
        .into_iter()
        .map(|id| {
            let descriptor = core_slot_descriptor_by_id(id);
            SlotTopology {
                title: descriptor
                    .map(|descriptor| descriptor.title)
                    .unwrap_or("Custom Slot")
                    .to_owned(),
                responsibility: descriptor
                    .map(|descriptor| descriptor.responsibility)
                    .unwrap_or("Custom catalog namespace without a core-owned lifecycle.")
                    .to_owned(),
                active_module: active_modules.get(id).cloned(),
                required: descriptor.is_some_and(|descriptor| descriptor.required),
                category: descriptor
                    .map(|descriptor| descriptor.category)
                    .unwrap_or("custom")
                    .to_owned(),
                order: descriptor.map(|descriptor| descriptor.order).unwrap_or(100),
                id: id.to_owned(),
            }
        })
        .collect::<Vec<_>>();
    slots.sort_by(|left, right| {
        left.order
            .cmp(&right.order)
            .then_with(|| left.id.cmp(&right.id))
    });
    slots
}
