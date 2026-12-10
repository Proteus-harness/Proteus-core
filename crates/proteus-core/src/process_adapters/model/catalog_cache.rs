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
use bytes::BufMut;

use super::{
    MODEL_DISCOVERY_BUDGET, MODEL_METADATA_BUDGET, ProcessExportClient, ProcessExportConfig,
};
use crate::contracts::{ModelCatalog, PROCESS_MODEL_CONTRACT_VERSION};

const TTL: Duration = Duration::from_secs(300);
const MAX_CONNECTIONS: usize = 32;
const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;
const MAX_SNAPSHOTS: usize = 64;

type CachedCatalog = Option<ModelCatalog>;
type SharedCatalog = Option<Arc<ModelCatalog>>;
type Entry = Arc<ConnectionCatalog>;
static CATALOGS: LazyLock<Mutex<HashMap<[u8; 32], Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CATALOG_ACCESSES: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct ConnectionCatalog {
    cached: Mutex<Option<(Option<Instant>, SharedCatalog)>>,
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

    fn record(&self, catalog: CachedCatalog) -> SharedCatalog {
        let catalog = catalog.map(Arc::new);
        *self.cached.lock().unwrap() = Some((Some(Instant::now()), catalog.clone()));
        catalog
    }

    fn last(&self) -> SharedCatalog {
        self.cached.lock().unwrap().as_ref()?.1.clone()
    }

    /// Stale positive choices may be displayed while discovery runs. A
    /// negative answer is authoritative for display only until its TTL expires.
    fn for_display(&self) -> Option<SharedCatalog> {
        let cached = self.cached.lock().unwrap();
        let (fetched, catalog) = cached.as_ref()?;
        if catalog.is_some() || fetched.is_some_and(|time| time.elapsed() < TTL) {
            Some(catalog.clone())
        } else {
            None
        }
    }

    fn fresh(&self) -> Option<SharedCatalog> {
        let cached = self.cached.lock().unwrap();
        let (fetched, catalog) = cached.as_ref()?;
        fetched.filter(|time| time.elapsed() < TTL)?;
        Some(catalog.clone())
    }
}

impl ProcessExportConfig {
    fn catalog_entry(&self, workspace: &Path) -> Option<Entry> {
        find_connection(&self.model_catalog_key(workspace).ok()?)
    }

    pub(crate) fn cached_model_catalog(&self, workspace: &Path) -> Option<CachedCatalog> {
        self.catalog_entry(workspace)?
            .fresh()
            .map(|catalog| catalog.map(Arc::unwrap_or_clone))
    }

    pub(crate) fn model_catalog_for_display(&self, workspace: &Path) -> Option<CachedCatalog> {
        self.catalog_entry(workspace)?
            .for_display()
            .map(|catalog| catalog.map(Arc::unwrap_or_clone))
    }

    pub(crate) fn last_model_catalog(&self, workspace: &Path) -> Option<ModelCatalog> {
        self.catalog_entry(workspace)?
            .last()
            .map(Arc::unwrap_or_clone)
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
                    .get_or_insert((None, Some(Arc::new(catalog))));
            }
        });
    }

    pub(crate) async fn interactive_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
    ) -> Result<CachedCatalog> {
        self.read_model_catalog(workspace, timeout_ms, MODEL_METADATA_BUDGET, false)
            .await
    }

    pub(crate) async fn discover_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
    ) -> Result<CachedCatalog> {
        self.read_model_catalog(workspace, timeout_ms, MODEL_DISCOVERY_BUDGET, false)
            .await
    }

    pub(crate) async fn refresh_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
    ) -> Result<CachedCatalog> {
        self.read_model_catalog(workspace, timeout_ms, MODEL_METADATA_BUDGET, true)
            .await
    }

    async fn read_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
        budget: Duration,
        refresh: bool,
    ) -> Result<CachedCatalog> {
        let Ok(key) = self.model_catalog_key(workspace) else {
            return self
                .fetch_model_catalog(workspace, timeout_ms, budget)
                .await;
        };
        let entry = connection_entry(key);
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok(catalog.map(Arc::unwrap_or_clone));
        }
        // A short selection lookup must also stay bounded when a background
        // request already owns this connection's discovery lock.
        let started = Instant::now();
        let _fetch = tokio::time::timeout(budget, entry.fetching.lock())
            .await
            .map_err(|_| {
                anyhow::anyhow!("process module {:?}: catalog timed out", self.module_id())
            })?;
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok(catalog.map(Arc::unwrap_or_clone));
        }

        // The cache and disk write share the exact fetched value. Only the
        // caller that needs an owned catalog may copy its model metadata.
        let remaining = budget.saturating_sub(started.elapsed());
        let catalog = entry.record(
            self.fetch_model_catalog(workspace, timeout_ms, remaining)
                .await?,
        );
        if let Some(path) = snapshot_path(&key) {
            let snapshot = catalog.clone();
            let _ = tokio::task::spawn_blocking(move || write_snapshot(&path, snapshot.as_deref()))
                .await;
        }
        Ok(catalog.map(Arc::unwrap_or_clone))
    }

    async fn fetch_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
        budget: Duration,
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
        client.model_catalog(budget).await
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
    let name = crate::digest_hex::encode(key);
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
    // An oversize live catalog is still valid; don't build its entire disk encoding.
    let mut bytes = Vec::with_capacity(128);
    let bounded = (&mut bytes).limit(MAX_SNAPSHOT_BYTES).writer();
    match serde_json::to_writer(bounded, catalog) {
        Ok(()) => {}
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => return Ok(()),
        Err(error) => return Err(error.into()),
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

    fn test_catalog() -> ModelCatalog {
        serde_json::from_value(serde_json::json!({"models": [{
            "id": "model", "display_name": "Model", "description": null, "hidden": false,
            "reasoning_efforts": ["low", "high"], "default_reasoning_effort": "high"
        }]}))
        .unwrap()
    }

    #[test]
    fn display_accepts_stale_choices_but_not_a_stale_negative() {
        let entry = ConnectionCatalog::default();
        assert!(entry.for_display().is_none());

        let now = Instant::now();
        let catalog = Arc::new(test_catalog());
        for stamp in [None, Some(now - TTL), Some(now)] {
            for value in [None, Some(catalog.clone())] {
                *entry.cached.lock().unwrap() = Some((stamp, value.clone()));
                let previous = entry.fresh().or_else(|| entry.last().map(Some));
                let displayed = entry.for_display();
                assert_eq!(displayed, previous);
                assert_eq!(displayed.is_some(), value.is_some() || stamp == Some(now));
            }
        }
    }

    #[test]
    fn disk_snapshot_retains_efforts_without_becoming_fresh() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        let catalog = test_catalog();
        write_snapshot(&path, Some(&catalog)).unwrap();
        let saved = read_snapshot(&path).unwrap();
        assert_eq!(saved, catalog);
        let entry = ConnectionCatalog::default();
        *entry.cached.lock().unwrap() = Some((None, Some(Arc::new(saved))));
        assert!(entry.fresh().is_none());
        assert_eq!(entry.last().as_deref(), Some(&catalog));

        std::fs::write(&path, b"{incomplete").unwrap();
        assert!(read_snapshot(&path).is_none());
        write_snapshot(&path, None).unwrap();
        assert!(!path.exists());
    }
    #[test]
    fn disk_snapshot_accepts_exact_budget_and_keeps_it_on_oversize_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        let mut catalog = test_catalog();
        catalog.models[0].description = Some(String::new());
        let padding = MAX_SNAPSHOT_BYTES - serde_json::to_vec(&catalog).unwrap().len();
        catalog.models[0].description = Some("x".repeat(padding));
        write_snapshot(&path, Some(&catalog)).unwrap();
        let exact = std::fs::read(&path).unwrap();
        assert_eq!(exact.len(), MAX_SNAPSHOT_BYTES);
        assert_eq!(read_snapshot(&path).as_ref(), Some(&catalog));

        catalog.models[0].description.as_mut().unwrap().push('x');
        write_snapshot(&path, Some(&catalog)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), exact);
    }

    #[test]
    fn refresh_shares_saved_revision_and_owned_output_cannot_modify_it() {
        let entry = ConnectionCatalog::default();
        assert!(entry.fresh().is_none());
        let catalog = test_catalog();
        let refreshed = entry.record(Some(catalog.clone())).unwrap();
        assert!(Arc::ptr_eq(&refreshed, &entry.last().unwrap()));
        assert!(Arc::ptr_eq(&refreshed, &entry.fresh().unwrap().unwrap()));

        let writer = Arc::clone(&refreshed);
        let mut owned = Arc::unwrap_or_clone(refreshed);
        owned.models.clear();
        assert_eq!(entry.last().as_deref(), Some(&catalog));

        let mut replacement = catalog.clone();
        replacement.models[0].display_name = "Later".into();
        entry.record(Some(replacement.clone()));
        assert_eq!(entry.last().as_deref(), Some(&replacement));

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.json");
        write_snapshot(&path, Some(writer.as_ref())).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            serde_json::to_vec(&catalog).unwrap()
        );

        assert!(entry.record(None).is_none());
        assert_eq!(entry.fresh(), Some(None));
        assert!(entry.last().is_none());
    }
}
