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

    pub(crate) fn tool_available(&self, name: &str) -> bool {
        if self.disabled_components.is_empty()
            || crate::tools::RequestUserInputTool::named(name).is_some()
        {
            return true;
        }
        if let Some(owner) = self.tools.owners.get(name) {
            return self.component_enabled(&owner.component_id);
        }
        !self
            .disabled_components
            .iter()
            .any(|entry| entry.unbound_tools.iter().any(|n| n == name))
    }

    pub(crate) fn available_tools(&self) -> impl Iterator<Item = &String> {
        self.tools
            .enabled
            .iter()
            .filter(|name| self.tool_available(name))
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
