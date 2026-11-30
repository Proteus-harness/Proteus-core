use super::AppServerHandle;
use anyhow::Result;
use proteus_contracts::app_protocol::{addons::*, http::SetConfigBuilderRequest};

impl AppServerHandle {
    pub async fn addons_snapshot(&self) -> AppAddonsSnapshot {
        // All four projections come from the same runtime generation.
        let snapshot = self.runtime.snapshot().await;
        let registry = &snapshot.registry;
        let mut catalogs = Vec::with_capacity(registry.context_providers.len());
        for (id, provider) in &registry.context_providers {
            let (catalog, error) = match provider.skill_catalog(&registry.cwd).await {
                Ok(catalog) => (catalog, None),
                Err(error) => (None, Some(format!("{error:#}"))),
            };
            catalogs.push(AppSkillCatalog {
                provider: id.clone(),
                catalog,
                error,
            });
        }
        let config = snapshot.assembly_plan.config();
        let settings = AppAddonsUpdate {
            addons: config.addons.clone(),
            mcp_servers: config.tools.mcp_servers.clone(),
        };
        let mcp_servers = registry.mcp_servers.clone();
        let plugins = registry.plugins.clone();
        drop(snapshot);
        AppAddonsSnapshot {
            reload_error: self.profile_error.lock().await.clone(),
            writable: self.config_path.is_some(),
            settings,
            catalogs,
            mcp_servers,
            plugins,
        }
    }

    pub async fn set_addons(&self, update: AppAddonsUpdate) -> Result<AppAddonsSnapshot> {
        self.set_profile_config(SetConfigBuilderRequest {
            addon_settings: Some(update),
            ..Default::default()
        })
        .await?;
        Ok(self.addons_snapshot().await)
    }
}
