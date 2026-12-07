use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;

use super::{ProcessExportClient, ProcessExportConfig};
use crate::contracts::{ModelCatalog, PROCESS_MODEL_CONTRACT_VERSION};

const TTL: Duration = Duration::from_secs(300);
const MAX_CONNECTIONS: usize = 32;

type CachedCatalog = Option<ModelCatalog>;
type Entry = Arc<ConnectionCatalog>;
static CATALOGS: LazyLock<Mutex<HashMap<[u8; 32], Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
struct ConnectionCatalog {
    cached: Mutex<Option<(Instant, CachedCatalog)>>,
    fetching: tokio::sync::Mutex<()>,
}

impl ConnectionCatalog {
    fn fresh(&self) -> Option<CachedCatalog> {
        let cached = self.cached.lock().unwrap();
        let (fetched, catalog) = cached.as_ref()?;
        (fetched.elapsed() < TTL).then(|| catalog.clone())
    }
}

impl ProcessExportConfig {
    pub(crate) fn cached_model_catalog(&self, workspace: &Path) -> Option<CachedCatalog> {
        let key = self.model_catalog_key(workspace).ok()?;
        let entry = CATALOGS.lock().unwrap().get(&key)?.clone();
        entry.fresh()
    }

    pub(crate) fn last_model_catalog(&self, workspace: &Path) -> Option<ModelCatalog> {
        let key = self.model_catalog_key(workspace).ok()?;
        let entry = CATALOGS.lock().unwrap().get(&key)?.clone();
        entry.cached.lock().unwrap().as_ref()?.1.clone()
    }

    pub(crate) async fn interactive_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
    ) -> Result<CachedCatalog> {
        self.read_model_catalog(workspace, timeout_ms, false).await
    }

    pub(crate) async fn refresh_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
    ) -> Result<CachedCatalog> {
        self.read_model_catalog(workspace, timeout_ms, true).await
    }

    async fn read_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
        refresh: bool,
    ) -> Result<CachedCatalog> {
        let Ok(key) = self.model_catalog_key(workspace) else {
            return self.fetch_model_catalog(workspace, timeout_ms).await;
        };
        let entry = {
            let mut catalogs = CATALOGS.lock().unwrap();
            if catalogs.len() >= MAX_CONNECTIONS && !catalogs.contains_key(&key) {
                catalogs.retain(|_, entry| {
                    Arc::strong_count(entry) > 1
                        || entry
                            .cached
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|(time, _)| time.elapsed() < TTL)
                });
            }
            if catalogs.len() < MAX_CONNECTIONS || catalogs.contains_key(&key) {
                catalogs.entry(key).or_default().clone()
            } else {
                Entry::default()
            }
        };
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok(catalog);
        }
        let _fetch = entry.fetching.lock().await;
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok(catalog);
        }

        let catalog = self.fetch_model_catalog(workspace, timeout_ms).await?;
        *entry.cached.lock().unwrap() = Some((Instant::now(), catalog.clone()));
        Ok(catalog)
    }

    async fn fetch_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
    ) -> Result<CachedCatalog> {
        let config = self.clone();
        let workspace = workspace.to_path_buf();
        let client = tokio::task::spawn_blocking(move || {
            ProcessExportClient::connect(
                "model",
                PROCESS_MODEL_CONTRACT_VERSION,
                config,
                &workspace,
                timeout_ms,
            )
        })
        .await??;
        client.model_catalog().await
    }
}
