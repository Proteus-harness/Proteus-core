//! One immediate edit under the ordinary profile transaction. The caller never
//! supplies tool names or owner bindings; those come from the active registry.
use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::app_server) struct ComponentSwitch {
    id: String,
    enabled: bool,
}

impl AppServerHandle {
    pub(in crate::app_server) async fn component_switches(&self) -> BTreeMap<String, bool> {
        let runtime = self.runtime.snapshot().await;
        let config = runtime.assembly_plan.authored_config();
        config
            .components
            .keys()
            .filter(|id| config.switchable_component(id))
            .map(|id| (id.clone(), config.component_enabled(id)))
            .collect()
    }

    pub(in crate::app_server) async fn set_component_switch(
        &self,
        change: ComponentSwitch,
    ) -> Result<ConfigBuilderSnapshot> {
        let server = self.clone();
        tokio::spawn(async move {
            server
                .set_config_builder_owned(
                    Default::default(),
                    Some(change),
                    server.config_builder_snapshot(),
                )
                .await
        })
        .await
        .context("component switch task failed")?
    }

    pub(super) async fn apply_switch(
        &self,
        config: &mut AppConfig,
        change: ComponentSwitch,
    ) -> Result<()> {
        let ComponentSwitch { id, enabled } = change;
        anyhow::ensure!(
            config.switchable_component(&id),
            "unknown or required component: {id}"
        );
        if config.component_enabled(&id) == enabled {
            return Ok(());
        }
        if enabled {
            config.disabled_components.retain(|entry| entry.id != id);
        } else {
            let runtime = self.runtime.snapshot().await;
            let mut unbound_tools = Vec::new();
            let inventory = &runtime.registry.tool_inventory;
            let owners = inventory
                .rows
                .iter()
                .map(|(owner, tool)| (&tool.name, owner))
                .chain(
                    inventory
                        .conflicts
                        .iter()
                        .map(|(name, _, other)| (name, other)),
                );
            for (name, source) in owners {
                if source.process_owner().is_some_and(|o| o.component_id == id)
                    && !config.tools.owners.contains_key(name)
                {
                    unbound_tools.push(name.clone());
                }
            }
            unbound_tools.sort_unstable();
            unbound_tools.dedup();
            config
                .disabled_components
                .push(crate::core::DisabledComponent { id, unbound_tools });
        }
        Ok(())
    }
}

/// A builder client owns only the visible rows. Preserve hidden selections,
/// including hook positions, across unrelated edits and later reconnection.
pub(super) fn replace_visible(
    mut next: Vec<String>,
    current: &[String],
    available: impl Fn(&str) -> bool,
) -> Vec<String> {
    next.retain(|name| available(name));
    for (index, name) in current
        .iter()
        .enumerate()
        .filter(|(_, name)| !available(name))
    {
        next.insert(index.min(next.len()), name.clone());
    }
    next
}
