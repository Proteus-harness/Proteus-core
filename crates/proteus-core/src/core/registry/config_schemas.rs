//! Read-only configuration discovery, independent of behavior slot dispatch.
use crate::domain::ModuleConfigSchema;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Default)]
pub(crate) struct ConfigSchemas {
    pub schemas: BTreeMap<(String, String), ModuleConfigSchema>,
    pub errors: Vec<String>,
}

impl super::RuntimeRegistry {
    pub(crate) async fn config_schemas(&self) -> ConfigSchemas {
        let components = Arc::clone(&self.components);
        let cwd = self.cwd.clone();
        match tokio::task::spawn_blocking(move || {
            let mut result = ConfigSchemas::default();
            let cwd = match cwd.canonicalize() {
                Ok(cwd) => cwd,
                Err(error) => {
                    result.errors.push(format!(
                        "Не удалось открыть каталог {}: {error}",
                        cwd.display()
                    ));
                    return result;
                }
            };
            for component in components.iter() {
                match component.discovery_config_schemas(&cwd) {
                    Ok(schemas) => result.schemas.extend(schemas),
                    Err(error) => result.errors.push(format!(
                        "Не удалось прочитать описание настроек компонента {}: {error:#}",
                        component.component_id()
                    )),
                }
            }
            result
        })
        .await
        {
            Ok(result) => result,
            Err(error) => ConfigSchemas {
                schemas: BTreeMap::new(),
                errors: vec![format!("Не удалось прочитать описание настроек: {error}")],
            },
        }
    }
}
