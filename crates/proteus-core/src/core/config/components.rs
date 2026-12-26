//! Keep the authored selections while a process component is unplugged.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisabledComponent {
    pub id: String,
    /// Legacy profiles may select a tool by name alone. Capture these names
    /// before disconnecting: discovery must never start a disabled worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbound_tools: Vec<String>,
}

impl AppConfig {
    pub(crate) fn component_enabled(&self, id: &str) -> bool {
        !self.disabled_components.iter().any(|c| c.id == id)
    }

    pub(crate) fn switchable_component(&self, id: &str) -> bool {
        self.components.get(id).is_some_and(|component| {
            component.exports().all(|(slot, export, _)| match slot {
                "tool" | "hook" | "context_provider" => true,
                "policy" | "workflow" | "session_storage" | "context" => !self
                    .modules
                    .iter()
                    .any(|(kind, selected)| kind.as_str() == slot && selected == export),
                // Model connections and dedicated services have their own
                // admission and lifecycle. Never silently remove a dependency.
                _ => false,
            })
        })
    }

    pub(crate) fn validate_disabled_components(&self) -> Result<()> {
        for provider in &self.disabled_model_connections {
            anyhow::ensure!(
                self.export_owners("model", provider).count() == 1,
                "unknown or ambiguous model connection: {provider}"
            );
            anyhow::ensure!(
                self.selected_provider_profile()?
                    .is_none_or(|p| p.provider != *provider),
                "Подключение «{provider}» используется основной моделью. Сначала выберите другую модель."
            );
            if let Some(role) = self
                .agent_control
                .roles
                .iter()
                .find(|r| r.model.as_ref().is_some_and(|m| m.provider == *provider))
            {
                bail!(
                    "Подключение «{provider}» используется агентом «{}». Сначала смените его модель.",
                    role.name
                );
            }
        }
        let mut ids = std::collections::BTreeSet::new();
        for entry in &self.disabled_components {
            anyhow::ensure!(
                ids.insert(&entry.id),
                "duplicate disabled component: {}",
                entry.id
            );
            anyhow::ensure!(
                self.switchable_component(&entry.id),
                "unknown or required component cannot be disabled: {}",
                entry.id
            );
        }
        Ok(())
    }

    /// Filter both the launch declaration and its binding before any discovery.
    /// Other exports of the same process stay available and keep their config.
    pub(crate) fn enabled_components(
        &self,
    ) -> impl Iterator<
        Item = (
            &String,
            std::borrow::Cow<'_, crate::process_adapters::ProcessComponentConfig>,
        ),
    > {
        self.components.iter().filter_map(|(id, source)| {
            if !self.component_enabled(id) {
                return None;
            }
            let mut component = std::borrow::Cow::Borrowed(source);
            for provider in &self.disabled_model_connections {
                if source.export("model", provider).is_some() {
                    component.to_mut().remove_export("model", provider);
                }
            }
            component.exports().next()?;
            Some((id, component))
        })
    }

    pub(crate) fn tool_available(&self, name: &str) -> bool {
        self.tool_available_by(
            name,
            |component| !self.component_enabled(component),
            |name| {
                self.disabled_components
                    .iter()
                    .any(|entry| entry.unbound_tools.iter().any(|n| n == name))
            },
        )
    }

    fn tool_available_by(
        &self,
        name: &str,
        component_disabled: impl FnOnce(&str) -> bool,
        unbound_disabled: impl FnOnce(&str) -> bool,
    ) -> bool {
        if self.disabled_components.is_empty()
            || crate::tools::RequestUserInputTool::named(name).is_some()
        {
            return true;
        }
        if let Some(owner) = self.tools.owners.get(name) {
            return !component_disabled(&owner.component_id);
        }
        !unbound_disabled(name)
    }

    pub(crate) fn available_tools(&self) -> impl Iterator<Item = &String> {
        use std::collections::HashSet;
        // Work from this immutable config snapshot. Small profiles and the
        // single-name predicate retain their existing allocation-free path.
        let mut index = (self.tools.enabled.len() >= 64
            && self
                .disabled_components
                .iter()
                .map(|entry| 1 + entry.unbound_tools.len())
                .sum::<usize>()
                >= 64)
            .then_some((None, None));
        self.tools
            .enabled
            .iter()
            .filter(move |name| match &mut index {
                Some((components, unbound)) => self.tool_available_by(
                    name,
                    |component| {
                        components
                            .get_or_insert_with(|| {
                                self.disabled_components
                                    .iter()
                                    .map(|entry| entry.id.as_str())
                                    .collect::<HashSet<_>>()
                            })
                            .contains(component)
                    },
                    |name| {
                        unbound
                            .get_or_insert_with(|| {
                                self.disabled_components
                                    .iter()
                                    .flat_map(|entry| {
                                        entry.unbound_tools.iter().map(String::as_str)
                                    })
                                    .collect::<HashSet<_>>()
                            })
                            .contains(name)
                    },
                ),
                None => self.tool_available(name),
            })
    }

    pub(crate) fn hook_available(&self, name: &str) -> bool {
        !self.disabled_components.iter().any(|entry| {
            self.components
                .get(&entry.id)
                .is_some_and(|c| c.export("hook", name).is_some())
        })
    }

    pub(crate) fn available_hooks(&self) -> impl Iterator<Item = &String> {
        self.modules
            .hooks
            .iter()
            .filter(|name| self.hook_available(name))
    }
}
