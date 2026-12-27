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
use tokio::sync::{OwnedMutexGuard, Semaphore};

use super::{
    CatalogRead, MODEL_DISCOVERY_BUDGET, MODEL_METADATA_BUDGET, ProcessExportClient,
    ProcessExportConfig,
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
static BACKGROUND_SNAPSHOT_WRITES: Semaphore = Semaphore::const_new(4);

#[derive(Default)]
struct ConnectionCatalog {
    cached: Mutex<Option<(Option<Instant>, SharedCatalog)>>,
    fetching: Arc<tokio::sync::Mutex<()>>,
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
        let retired = self
            .cached
            .lock()
            .unwrap()
            .replace((Some(Instant::now()), catalog.clone()));
        drop(retired);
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
        find_connection(&self.execution_key(workspace).ok()?)
    }

    pub(crate) fn cached_model_catalog(&self, workspace: &Path) -> Option<SharedCatalog> {
        self.catalog_entry(workspace)?.fresh()
    }

    pub(crate) fn model_catalog_for_display(&self, workspace: &Path) -> Option<SharedCatalog> {
        self.catalog_entry(workspace)?.for_display()
    }

    pub(crate) fn last_model_catalog(&self, workspace: &Path) -> SharedCatalog {
        self.catalog_entry(workspace)?.last()
    }

    /// Disk data is enough to display choices but never counts as fresh discovery.
    pub(crate) fn preload_model_catalog(&self, workspace: &Path) {
        let Ok(key) = self.execution_key(workspace) else {
            return;
        };
        let Some(path) = snapshot_path(&key) else {
            return;
        };
        let (entry, _) = connection_entry(key);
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

    /// The second result says whether this read may have touched the worker.
    pub(crate) async fn read_model_catalog(
        &self,
        workspace: &Path,
        timeout_ms: u64,
        mode: CatalogRead,
    ) -> Result<(SharedCatalog, bool)> {
        let (budget, refresh) = match mode {
            CatalogRead::Interactive => (MODEL_METADATA_BUDGET, false),
            CatalogRead::Discover => (MODEL_DISCOVERY_BUDGET, false),
            CatalogRead::Refresh => (MODEL_METADATA_BUDGET, true),
        };
        let Ok(key) = self.execution_key(workspace) else {
            let catalog = self
                .fetch_model_catalog(workspace, timeout_ms, budget)
                .await?
                .map(Arc::new);
            return Ok((catalog, true));
        };
        let (entry, registered) = connection_entry(key);
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok((catalog, false));
        }
        // A short selection lookup must also stay bounded when a background
        // request already owns this connection's discovery lock.
        let started = Instant::now();
        let fetch = tokio::time::timeout(budget, entry.fetching.clone().lock_owned())
            .await
            .map_err(|_| {
                anyhow::anyhow!("process module {:?}: catalog timed out", self.module_id())
            })?;
        if !refresh && let Some(catalog) = entry.fresh() {
            return Ok((catalog, false));
        }

        // The cache and disk write share the exact fetched value. Only the
        // caller that needs an owned catalog may copy its model metadata.
        let remaining = budget.saturating_sub(started.elapsed());
        let catalog = entry.record(
            self.fetch_model_catalog(workspace, timeout_ms, remaining)
                .await?,
        );
        if let Some(path) = snapshot_path(&key) {
            save_after_fetch(
                entry,
                fetch,
                catalog.clone(),
                registered.then_some(&BACKGROUND_SNAPSHOT_WRITES),
                move |snapshot| write_snapshot(&path, snapshot.as_deref()),
            )
            .await;
        }
        Ok((catalog, true))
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

async fn save_after_fetch(
    entry: Entry,
    fetch: OwnedMutexGuard<()>,
    snapshot: SharedCatalog,
    background: Option<&'static Semaphore>,
    write: impl FnOnce(SharedCatalog) -> Result<()> + Send + 'static,
) {
    // Cached positive choices are ready now. Bound detached work globally;
    // on saturation, keep the caller-owned wait instead of queuing a new
    // background writer. An overflow entry isn't shared across callers, so
    // it also keeps the wait. Negative replies still await stale-file removal.
    let slot = snapshot
        .as_ref()
        .and(background)
        .and_then(|background| background.try_acquire().ok());
    let detach = slot.is_some();
    let written = tokio::task::spawn_blocking(move || {
        // Keep the same registry entry and fetch order until the snapshot is
        // published, including after cancellation of a caller-backed wait.
        let _slot = slot;
        let _entry = entry;
        let _fetch = fetch;
        write(snapshot)
    });
    if !detach {
        let _ = written.await;
    }
}

fn find_connection(key: &[u8; 32]) -> Option<Entry> {
    let catalogs = CATALOGS.lock().unwrap();
    let entry = catalogs.get(key)?;
    entry.touch();
    Some(entry.clone())
}

/// The second result confirms other lookups share this entry while it is owned.
fn connection_entry(key: [u8; 32]) -> (Entry, bool) {
    let mut catalogs = CATALOGS.lock().unwrap();
    if let Some(entry) = catalogs.get(&key) {
        entry.touch();
        return (entry.clone(), true);
    }
    let retired = if catalogs.len() >= MAX_CONNECTIONS {
        let oldest = catalogs
            .iter()
            .filter(|(_, entry)| Arc::strong_count(entry) == 1)
            .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
            .map(|(key, _)| *key);
        oldest.and_then(|key| catalogs.remove(&key))
    } else {
        None
    };
    let entry = Entry::default();
    entry.touch();
    let registered = catalogs.len() < MAX_CONNECTIONS;
    if registered {
        catalogs.insert(key, entry.clone());
    }
    // An evicted connection can own the last copy of its catalog.
    drop(catalogs);
    drop(retired);
    (entry, registered)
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
    const PREFIX_BYTES: usize = 4 * 1024;
    const READ_LIMIT: u64 = MAX_SNAPSHOT_BYTES as u64 + 1;
    let mut file = std::fs::File::open(path).ok()?;
    let mut prefix = [0; PREFIX_BYTES];
    let mut len = 0;
    while len < prefix.len() {
        match file.read(&mut prefix[len..]) {
            Ok(0) => break,
            Ok(bytes) => len += bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let mut owned;
    let bytes = if len == PREFIX_BYTES {
        owned = Vec::new();
        if let Ok(metadata) = file.metadata()
            && metadata.is_file()
        {
            // This is only a size hint. The full length is still checked.
            let hint = metadata.len().saturating_add(1).min(READ_LIMIT) as usize;
            let _ = owned.try_reserve_exact(hint);
        }
        // If the hint could not reserve memory, keep the ordinary bounded read.
        owned.try_reserve_exact(PREFIX_BYTES).ok()?;
        owned.extend_from_slice(&prefix);
        file.take(READ_LIMIT - PREFIX_BYTES as u64)
            .read_to_end(&mut owned)
            .ok()?;
        owned.as_slice()
    } else {
        &prefix[..len]
    };
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let catalog: ModelCatalog = serde_json::from_slice(bytes).ok()?;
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
    fn disk_snapshot_read_still_requires_exact_bytes_at_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.json");
        let catalog = test_catalog();
        let mut bytes = serde_json::to_vec(&catalog).unwrap();
        bytes.resize(MAX_SNAPSHOT_BYTES, b' ');
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(read_snapshot(&path), Some(catalog));
        bytes.push(b' ');
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_snapshot(&path).is_none());
        bytes.pop();
        bytes[MAX_SNAPSHOT_BYTES - 1] = b'x';
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_snapshot(&path).is_none());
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

    #[tokio::test]
    async fn positive_catalog_returns_before_disk_but_a_new_fetch_stays_ordered() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("catalog.json");
        let entry = Entry::default();
        let gate = entry.fetching.clone().lock_owned().await;
        let old = test_catalog();
        let cached = entry.record(Some(old.clone()));
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let path = file.clone();
        let disk = move |snapshot: SharedCatalog| {
            let _ = started.send(());
            let _ = parked.recv();
            write_snapshot(&path, snapshot.as_deref())
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            save_after_fetch(entry.clone(), gate, cached, Some(&SLOT), disk),
        )
        .await
        .expect("positive catalogue waited for the parked snapshot");
        running.await.unwrap();
        assert_eq!(entry.fresh().unwrap().as_deref(), Some(&old));
        assert!(!file.exists());
        assert_eq!(SLOT.available_permits(), 0);

        let mut following = Box::pin(entry.fetching.clone().lock_owned());
        assert!(futures_util::poll!(&mut following).is_pending());
        drop(release);
        let gate = following.await;
        assert_eq!(read_snapshot(&file).as_ref(), Some(&old));

        let mut new = old;
        new.models[0].display_name = "Later".into();
        let cached = entry.record(Some(new.clone()));
        let path = file.clone();
        save_after_fetch(entry.clone(), gate, cached, Some(&SLOT), move |snapshot| {
            write_snapshot(&path, snapshot.as_deref())
        })
        .await;
        let _gate = entry.fetching.lock().await;
        assert_eq!(read_snapshot(&file).as_ref(), Some(&new));
    }

    #[tokio::test]
    async fn saturated_or_negative_writes_wait_and_keep_order_after_cancellation() {
        static NO_BACKGROUND: Semaphore = Semaphore::const_new(0);
        static BACKGROUND: Semaphore = Semaphore::const_new(1);
        for (positive, background) in [
            (true, Some(&NO_BACKGROUND)),
            (false, Some(&BACKGROUND)),
            (true, None),
        ] {
            let home = tempfile::tempdir().unwrap();
            let file = home.path().join("catalog.json");
            let old = test_catalog();
            write_snapshot(&file, Some(&old)).unwrap();
            let entry = Entry::default();
            let lifetime = Arc::downgrade(&entry);
            let fetching = entry.fetching.clone();
            let gate = fetching.clone().lock_owned().await;
            let cached = entry.record(positive.then_some(old.clone()));
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, parked) = std::sync::mpsc::channel::<()>();
            let path = file.clone();
            let caller = tokio::spawn(save_after_fetch(
                entry,
                gate,
                cached,
                background,
                move |snapshot| {
                    let _ = started.send(());
                    let _ = parked.recv();
                    write_snapshot(&path, snapshot.as_deref())
                },
            ));
            running.await.unwrap();
            assert!(
                !caller.is_finished(),
                "fallback released the caller before disk"
            );
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            assert!(
                fetching.try_lock().is_err(),
                "canceled caller released the write gate"
            );
            assert!(
                lifetime.upgrade().is_some(),
                "pending snapshot lost registry ownership"
            );
            assert_eq!(read_snapshot(&file).as_ref(), Some(&old));
            let successor = lifetime.upgrade().unwrap();
            let mut following = Box::pin(fetching.clone().lock_owned());
            assert!(futures_util::poll!(&mut following).is_pending());
            drop(release);
            let gate = following.await;
            assert_eq!(file.exists(), positive);
            let mut newer = old;
            newer.models[0].display_name = "Winning refresh".into();
            let snapshot = successor.record(Some(newer.clone()));
            let path = file.clone();
            save_after_fetch(successor, gate, snapshot, None, move |snapshot| {
                write_snapshot(&path, snapshot.as_deref())
            })
            .await;
            assert_eq!(read_snapshot(&file).as_ref(), Some(&newer));
        }
    }

    #[tokio::test]
    async fn a_late_snapshot_from_another_profile_cannot_replace_the_new_profile() {
        static SLOTS: Semaphore = Semaphore::const_new(2);
        let home = tempfile::tempdir().unwrap();
        let key_a = [0x12; 32];
        let key_b = [0x34; 32];
        let path = |key| home.path().join(crate::digest_hex::encode(key) + ".json");
        let (first, _) = connection_entry(key_a);
        let (next, _) = connection_entry(key_b);
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let original = test_catalog();
        let mut replacement = original.clone();
        replacement.models[0].display_name = "Other profile".into();

        let file_a = path(&key_a);
        save_after_fetch(
            first.clone(),
            first.fetching.clone().lock_owned().await,
            first.record(Some(original.clone())),
            Some(&SLOTS),
            move |snapshot| {
                let _ = parked.recv();
                write_snapshot(&file_a, snapshot.as_deref())
            },
        )
        .await;
        let file_b = path(&key_b);
        save_after_fetch(
            next.clone(),
            next.fetching.clone().lock_owned().await,
            next.record(Some(replacement.clone())),
            Some(&SLOTS),
            move |snapshot| write_snapshot(&file_b, snapshot.as_deref()),
        )
        .await;
        let _written = tokio::time::timeout(Duration::from_secs(1), next.fetching.lock())
            .await
            .expect("unrelated profile waited for the old snapshot");
        assert!(!path(&key_a).exists());
        assert_eq!(read_snapshot(&path(&key_b)).as_ref(), Some(&replacement));
        drop(release);
        let _complete = first.fetching.lock().await;
        assert_eq!(read_snapshot(&path(&key_a)).as_ref(), Some(&original));
        assert_eq!(read_snapshot(&path(&key_b)).as_ref(), Some(&replacement));
    }

    #[test]
    fn graceful_runtime_drop_drains_an_already_admitted_snapshot() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("catalog.json");
        let disk = path.clone();
        let catalog = test_catalog();
        let entry = Entry::default();
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel();
        runtime.block_on(async {
            let fetch = entry.fetching.clone().lock_owned().await;
            let snapshot = entry.record(Some(catalog.clone()));
            save_after_fetch(entry, fetch, snapshot, Some(&SLOT), move |snapshot| {
                let _ = started.send(());
                let _ = parked.recv();
                write_snapshot(&disk, snapshot.as_deref())
            })
            .await;
            running.await.unwrap();
        });
        assert!(!path.exists(), "snapshot worker was deliberately parked");
        let (finished, observing) = std::sync::mpsc::channel();
        let dropping = std::thread::spawn(move || {
            drop(runtime);
            let _ = finished.send(());
        });
        assert!(observing.recv_timeout(Duration::from_millis(25)).is_err());
        drop(release);
        dropping.join().unwrap();
        observing.try_recv().unwrap();
        assert_eq!(read_snapshot(&path).as_ref(), Some(&catalog));
    }
}
