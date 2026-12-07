use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;

use super::{ProcessExportClient, ProcessExportConfig};
use crate::contracts::{ModelCatalog, PROCESS_MODEL_CONTRACT_VERSION};

const TTL: Duration = Duration::from_secs(300);
const MAX_CONNECTIONS: usize = 32;
const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;
const MAX_SNAPSHOTS: usize = 64;

type CachedCatalog = Option<ModelCatalog>;
type Entry = Arc<ConnectionCatalog>;
static CATALOGS: LazyLock<Mutex<HashMap<[u8; 32], Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CATALOG_ACCESSES: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct ConnectionCatalog {
    cached: Mutex<Option<(Option<Instant>, CachedCatalog)>>,
    fetching: tokio::sync::Mutex<()>,
    snapshot_loaded: OnceLock<()>,
    last_used: AtomicU64,
}

impl ConnectionCatalog {
    fn touch(&self) {
        self.last_used.store(
            CATALOG_ACCESSES.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }

    fn fresh(&self) -> Option<CachedCatalog> {
        let cached = self.cached.lock().unwrap();
        let (fetched, catalog) = cached.as_ref()?;
        fetched.filter(|time| time.elapsed() < TTL)?;
        Some(catalog.clone())
    }
}

impl ProcessExportConfig {
    pub(crate) fn cached_model_catalog(&self, workspace: &Path) -> Option<CachedCatalog> {
        let key = self.model_catalog_key(workspace).ok()?;
        let entry = find_connection(&key)?;
        entry.fresh()
    }

    pub(crate) fn last_model_catalog(&self, workspace: &Path) -> Option<ModelCatalog> {
        let key = self.model_catalog_key(workspace).ok()?;
        let entry = find_connection(&key)?;
        entry.cached.lock().unwrap().as_ref()?.1.clone()
    }

    /// Disk data is enough to display choices but never counts as fresh discovery.
    pub(crate) fn preload_model_catalog(&self, workspace: &Path) {
        let Ok(key) = self.model_catalog_key(workspace) else {
            return;
        };
        let Some(path) = snapshot_path(&key) else {
            return;
        };
        let entry = connection_entry(key);
        entry.snapshot_loaded.get_or_init(|| {
            if entry.cached.lock().unwrap().is_some() {
                return;
            }
            if let Some(catalog) = read_snapshot(&path) {
                entry
                    .cached
                    .lock()
                    .unwrap()
                    .get_or_insert((None, Some(catalog)));
            }
        });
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
        let entry = connection_entry(key);
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok(catalog);
        }
        let _fetch = entry.fetching.lock().await;
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok(catalog);
        }

        let catalog = self.fetch_model_catalog(workspace, timeout_ms).await?;
        *entry.cached.lock().unwrap() = Some((Some(Instant::now()), catalog.clone()));
        if let Some(path) = snapshot_path(&key) {
            let snapshot = catalog.clone();
            let _ =
                tokio::task::spawn_blocking(move || write_snapshot(&path, snapshot.as_ref())).await;
        }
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

fn find_connection(key: &[u8; 32]) -> Option<Entry> {
    let catalogs = CATALOGS.lock().unwrap();
    let entry = catalogs.get(key)?;
    entry.touch();
    Some(entry.clone())
}

fn connection_entry(key: [u8; 32]) -> Entry {
    let mut catalogs = CATALOGS.lock().unwrap();
    if let Some(entry) = catalogs.get(&key) {
        entry.touch();
        return entry.clone();
    }
    if catalogs.len() >= MAX_CONNECTIONS {
        let oldest = catalogs
            .iter()
            .filter(|(_, entry)| Arc::strong_count(entry) == 1)
            .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
            .map(|(key, _)| *key);
        if let Some(oldest) = oldest {
            catalogs.remove(&oldest);
        }
    }
    let entry = Entry::default();
    entry.touch();
    if catalogs.len() < MAX_CONNECTIONS {
        catalogs.insert(key, entry.clone());
    }
    entry
}

fn snapshot_path(key: &[u8; 32]) -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))?;
    let name = key
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Some(
        base.join("proteus/model-catalog-v1")
            .join(format!("{name}.json")),
    )
}

fn read_snapshot(path: &Path) -> Option<ModelCatalog> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let catalog: ModelCatalog = serde_json::from_slice(&bytes).ok()?;
    catalog.validate().ok()?;
    Some(catalog)
}

fn write_snapshot(path: &Path, catalog: Option<&ModelCatalog>) -> Result<()> {
    let Some(catalog) = catalog else {
        let _ = std::fs::remove_file(path);
        return Ok(());
    };
    let bytes = serde_json::to_vec(catalog)?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Ok(());
    }
    let directory = path.parent().expect("snapshot directory");
    std::fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&bytes)?;
    file.persist(path)?;
    prune_snapshots(directory, path);
    Ok(())
}

fn prune_snapshots(directory: &Path, written: &Path) {
    let mut snapshots: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            let name = path.file_stem()?.to_str()?;
            if path == written
                || path.extension()? != "json"
                || name.len() != 64
                || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !entry.file_type().ok()?.is_file()
            {
                return None;
            }
            Some((entry.metadata().ok()?.modified().ok()?, path))
        })
        .collect();
    if snapshots.len() >= MAX_SNAPSHOTS {
        snapshots.sort_unstable();
        for (_, path) in snapshots.iter().take(snapshots.len() + 1 - MAX_SNAPSHOTS) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_snapshot_retains_efforts_without_becoming_fresh() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        let catalog = serde_json::from_value(serde_json::json!({"models": [{
            "id": "model", "display_name": "Model", "description": null, "hidden": false,
            "reasoning_efforts": ["low", "high"], "default_reasoning_effort": "high"
        }]}))
        .unwrap();
        write_snapshot(&path, Some(&catalog)).unwrap();
        let saved = read_snapshot(&path).unwrap();
        assert_eq!(saved, catalog);
        let entry = ConnectionCatalog::default();
        *entry.cached.lock().unwrap() = Some((None, Some(saved)));
        assert!(entry.fresh().is_none());

        std::fs::write(&path, b"{incomplete").unwrap();
        assert!(read_snapshot(&path).is_none());
        write_snapshot(&path, None).unwrap();
        assert!(!path.exists());
    }
}
