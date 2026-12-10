use std::{
    collections::{BTreeSet, VecDeque},
    fs::Metadata,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use super::Telemetry;
use crate::domain::SessionId;

const MAX_LOGS: usize = 16;
const MAX_ENTRIES: usize = 128;
// Serialized telemetry budget; envelopes, tool outputs and compaction text are never retained.
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 1024 * 1024;

type Scope<'a> = (&'a Path, Option<SessionId>, Option<&'a Path>);

struct Key {
    path: PathBuf,
    session_id: Option<SessionId>,
    session_dir: Option<PathBuf>,
}

impl Key {
    fn new((path, session_id, session_dir): Scope<'_>) -> Self {
        Self {
            path: path.to_path_buf(),
            session_id,
            session_dir: session_dir.map(Path::to_path_buf),
        }
    }

    fn scope(&self) -> Scope<'_> {
        (&self.path, self.session_id, self.session_dir.as_deref())
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct SourceStamp {
    identity: [u64; 7],
}

impl SourceStamp {
    pub(super) fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(std::fs::metadata(path).ok()?)
    }

    pub(super) fn from_metadata(metadata: Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                identity: [
                    metadata.dev(),
                    metadata.ino(),
                    metadata.len(),
                    metadata.mtime() as u64,
                    metadata.mtime_nsec() as u64,
                    metadata.ctime() as u64,
                    metadata.ctime_nsec() as u64,
                ],
            })
        }
        // Without a strong change stamp, remain uncached rather than miss same-size rewrites.
        #[cfg(not(unix))]
        {
            None
        }
    }
}

struct Entry {
    key: Key,
    source: SourceStamp,
    telemetry: Arc<Telemetry>,
    bytes: usize,
}

#[derive(Default)]
struct Cache {
    entries: VecDeque<Entry>,
    bytes: usize,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

pub(super) fn get(scope: Scope<'_>, source: &SourceStamp) -> Option<Arc<Telemetry>> {
    let mut cache = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    // The most recently used scope is already at the back; a repeated read
    // needs neither a roster scan nor queue mutation.
    if let Some(entry) = cache.entries.back()
        && entry.key.scope() == scope
        && entry.source == *source
    {
        return Some(Arc::clone(&entry.telemetry));
    }
    let index = cache
        .entries
        .iter()
        .position(|entry| entry.key.scope() == scope)?;
    let entry = cache.entries.remove(index).unwrap();
    if entry.source != *source {
        cache.bytes -= entry.bytes;
        drop(cache);
        return None;
    }
    let telemetry = entry.telemetry.clone();
    cache.entries.push_back(entry);
    Some(telemetry)
}

pub(super) fn insert(scope: Scope<'_>, source: SourceStamp, telemetry: Arc<Telemetry>) {
    // Counting writer bounds work without allocating another serialized copy of the DTO.
    let Some(bytes) = crate::json_size::encoded_len(telemetry.as_ref(), MAX_ENTRY_BYTES) else {
        return;
    };
    // These owners outlive the guard: dropping the last view of a large
    // telemetry tree need not block readers of unrelated sessions.
    let _replaced;
    let mut evicted = Vec::new();
    let key = Key::new(scope);
    let mut cache = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    let mut known_log = false;
    if let Some(index) = cache.entries.iter().position(|entry| {
        let (path, session_id, session_dir) = entry.key.scope();
        if path != scope.0 {
            return false;
        }
        known_log = true;
        session_id == scope.1 && session_dir == scope.2
    }) {
        let old = cache.entries.remove(index).unwrap();
        cache.bytes -= old.bytes;
        _replaced = old.telemetry;
    }
    cache.bytes += bytes;
    cache.entries.push_back(Entry {
        key,
        source,
        telemetry,
        bytes,
    });
    while cache.entries.len() > MAX_ENTRIES || cache.bytes > MAX_BYTES {
        let old = cache.entries.pop_front().unwrap();
        cache.bytes -= old.bytes;
        evicted.push(old.telemetry);
    }
    // Reusing a path cannot add a distinct log, and eviction can only remove logs.
    if known_log || cache.entries.len() <= MAX_LOGS {
        return;
    }
    // Keep the longest suffix with at most MAX_LOGS distinct paths.
    let discard = {
        let mut logs = BTreeSet::new();
        cache
            .entries
            .iter()
            .rev()
            .position(|entry| {
                logs.insert(&entry.key.path);
                logs.len() > MAX_LOGS
            })
            .map_or(0, |keep| cache.entries.len() - keep)
    };
    for _ in 0..discard {
        let old = cache.entries.pop_front().unwrap();
        cache.bytes -= old.bytes;
        evicted.push(old.telemetry);
    }
}
