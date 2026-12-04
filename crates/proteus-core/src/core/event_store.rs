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

#[derive(Debug)]
pub struct JsonlEventStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl JsonlEventStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            lock: lock_for_path(&path),
            path,
        }
    }

    pub(crate) fn with_live_events(
        self,
        persist_deltas: bool,
        live: Arc<dyn EventSink>,
    ) -> impl EventSink {
        LoggedLiveEvents {
            log: self,
            persist_deltas,
            live,
        }
    }

    async fn append_record(&self, envelope: impl Borrow<EventEnvelope> + Send) -> Result<()> {
        let _guard = self.lock.lock().await;
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        let mut line = serde_json::to_vec(envelope.borrow())?;
        // Only the encoded bytes are needed across the asynchronous file operations.
        drop(envelope);
        line.push(b'\n');

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
            .with_context(|| format!("failed to open event log {}", self.path.display()))?;
        file.write_all(&line).await?;
        file.flush().await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl EventSink for JsonlEventStore {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        self.append_record(envelope).await
    }
}

struct LoggedLiveEvents {
    log: JsonlEventStore,
    persist_deltas: bool,
    live: Arc<dyn EventSink>,
}

#[async_trait::async_trait]
impl EventSink for LoggedLiveEvents {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        // The durable writer only reads the event. Keep the original owner
        // for the live sink, including when this delta is not persisted.
        let logged = if self.persist_deltas || !is_streaming_delta(&envelope.event) {
            self.log.append_record(&envelope).await
        } else {
            Ok(())
        };
        // Deliver live even after a durable failure, reporting the first error.
        logged.and(self.live.append(envelope).await)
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
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canonical_parent) = std::fs::canonicalize(parent)
    {
        return canonical_parent.join(name);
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

/// Fan-out sink: forwards every event to an ordered list of inner sinks.
/// If any inner sink fails, the first error is returned — but all inner
/// sinks still receive the event first (best-effort delivery).
#[cfg(test)]
#[derive(Clone)]
pub struct FanoutEventSink {
    sinks: Vec<Arc<dyn EventSink>>,
}

#[cfg(test)]
impl FanoutEventSink {
    pub fn new(sinks: Vec<Arc<dyn EventSink>>) -> Self {
        Self { sinks }
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl EventSink for FanoutEventSink {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        let Some((last, others)) = self.sinks.split_last() else {
            return Ok(());
        };
        let mut result = Ok(());
        for sink in others {
            // Keep the first failure without skipping any later deliveries.
            result = result.and(sink.append(envelope.clone()).await);
        }
        result.and(last.append(envelope).await)
    }
}

#[cfg(test)]
mod tests;
