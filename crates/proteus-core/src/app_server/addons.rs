use super::AppServerHandle;
use anyhow::Result;
use proteus_contracts::app_protocol::{addons::*, http::SetConfigBuilderRequest};

pub(super) fn settings(config: &crate::core::AppConfig) -> AppAddonsUpdate {
    AppAddonsUpdate {
        addons: config.addons.clone(),
        mcp_servers: config.tools.mcp_servers.clone(),
    }
}

impl AppServerHandle {
    pub async fn addons_snapshot(&self) -> AppAddonsSnapshot {
        // Capture one generation without retaining its unrelated registry state
        // while querying providers, which own their own client handles.
        let (settings, mcp_servers, plugins, providers, cwd) = {
            let snapshot = self.runtime.snapshot().await;
            let registry = &snapshot.registry;
            (
                settings(snapshot.assembly_plan.config()),
                registry.mcp_servers.clone(),
                registry.plugins.clone(),
                registry.context_providers.to_vec(),
                registry.cwd.clone(),
            )
        };
        let mut catalogs = Vec::with_capacity(providers.len());
        for provider in providers {
            let (catalog, error) = match provider.skill_catalog(&cwd).await {
                Ok(catalog) => (catalog, None),
                Err(error) => (None, Some(format!("{error:#}"))),
            };
            catalogs.push(AppSkillCatalog {
                provider: provider.module_id().to_owned(),
                catalog,
                error,
            });
        }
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
        self.save_profile_then(
            SetConfigBuilderRequest {
                addon_settings: Some(update),
                ..Default::default()
            },
            std::future::ready(()),
        )
        .await?;
        Ok(self.addons_snapshot().await)
    }
}
