use std::{
    borrow::Borrow,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
};

use anyhow::{Context, Result};
use tokio::{fs::OpenOptions, io::AsyncWriteExt, sync::Mutex};

use crate::{
    contracts::{EventSink, is_streaming_delta},
    domain::{Event, EventEnvelope},
    path_gates::PathGates,
};

pub(crate) struct JsonlEventStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
    persist_deltas: bool,
    live: Option<Arc<dyn EventSink>>,
}

impl JsonlEventStore {
    pub(crate) fn new(
        path: PathBuf,
        persist_deltas: bool,
        live: Option<Arc<dyn EventSink>>,
    ) -> Self {
        Self {
            lock: lock_for_path(&path),
            path,
            persist_deltas,
            live,
        }
    }

    async fn append_record(&self, envelope: impl Borrow<EventEnvelope> + Send) -> Result<()> {
        let _guard = self.lock.lock().await;
        let mut line = serde_json::to_vec(envelope.borrow())?;
        // Only the encoded bytes are needed across the asynchronous file operations.
        drop(envelope);
        line.push(b'\n');

        let mut options = OpenOptions::new();
        options.create(true).append(true);
        let opened = match options.open(&self.path).await {
            // Hot logs already have a parent. The fallback also recreates a
            // directory removed between appends, without caching its presence.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = self.path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .with_context(|| format!("failed to create {}", parent.display()))?;
                }
                options.open(&self.path).await
            }
            outcome => outcome,
        };
        let mut file =
            opened.with_context(|| format!("failed to open event log {}", self.path.display()))?;
        file.write_all(&line).await?;
        file.flush().await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl EventSink for JsonlEventStore {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        let persist = self.persist_deltas || !is_streaming_delta(&envelope.event);
        if let Some(live) = &self.live {
            // Keep the original envelope for live even when it is not logged.
            let logged = if persist {
                self.append_record(&envelope).await
            } else {
                Ok(())
            };
            // Deliver live even after a durable failure, reporting the first error.
            logged.and(live.append(envelope).await)
        } else if persist {
            // Without a live recipient, release the envelope before file IO.
            self.append_record(envelope).await
        } else {
            Ok(())
        }
    }
}

fn lock_for_path(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<StdMutex<PathGates>> = OnceLock::new();
    let key = canonicalize_lock_path(path);
    LOCKS
        .get_or_init(StdMutex::default)
        .lock()
        .expect("event store lock map poisoned")
        .gate(key)
}

fn canonicalize_lock_path(path: &Path) -> PathBuf {
    // The first append may create several missing directories. Resolve
    // the longest existing prefix so ordinary aliases already share a
    // gate, without altering the path used for file operations.
    for ancestor in path.ancestors() {
        let existing = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        if let Ok(mut canonical) = std::fs::canonicalize(existing)
            && let Ok(suffix) = path.strip_prefix(ancestor)
        {
            if !suffix.as_os_str().is_empty() {
                canonical.push(suffix);
            }
            return canonical;
        }
    }
    path.to_path_buf()
}

#[derive(Debug, Default)]
pub struct InMemoryEventStore {
    events: Mutex<Vec<EventEnvelope>>,
}

impl InMemoryEventStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .await
            .iter()
            .map(|envelope| envelope.event.clone())
            .collect()
    }

    pub async fn envelopes(&self) -> Vec<EventEnvelope> {
        self.events.lock().await.clone()
    }
}

#[async_trait::async_trait]
impl EventSink for InMemoryEventStore {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        self.events.lock().await.push(envelope);
        Ok(())
    }
}

impl From<InMemoryEventStore> for Arc<dyn EventSink> {
    fn from(store: InMemoryEventStore) -> Self {
        Arc::new(store)
    }
}

#[cfg(test)]
mod tests;
