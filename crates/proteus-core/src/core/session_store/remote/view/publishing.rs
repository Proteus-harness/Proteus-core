//! Serve verified startup rows while their disposable disk index is being written.
use super::{
    AppContextHistorySummary, AppTranscriptPage, AppTranscriptTurns, CachedTranscriptPage,
    DisplayRows, RemoteCacheSource, RemoteSessionStore, SessionUsageSnapshot, cache,
};
mod staged;
pub(super) use staged::Staged;
use std::sync::Arc;
use tokio::{
    runtime::Handle,
    sync::{Semaphore, SemaphorePermit},
};

// Only one large projection may outlive the startup call in this process.
// Readers of other sessions keep the ordinary synchronous publication path.
static SLOT: Semaphore = Semaphore::const_new(1);

pub(super) struct Reservation {
    permit: SemaphorePermit<'static>,
    revision: String,
    staged: Option<Staged>,
}

pub(super) fn admit(
    rows: &PendingRows,
    source: &RemoteCacheSource,
) -> Option<(Handle, Reservation)> {
    let runtime = Handle::try_current().ok()?;
    // A few hundred command results can cost more to publish than thousands
    // of short messages. Defer these only when disk staging actually succeeded.
    let many = rows.len() >= 4_096;
    let large = rows.exceeds_budget();
    if !many && !large {
        return None;
    }
    let reservation = reserve(rows, source, large)?;
    (many || matches!(rows, PendingRows::Staged(_)) || reservation.staged.is_some())
        .then_some((runtime, reservation))
}

pub(super) fn pin(rows: &PendingRows, source: &RemoteCacheSource) -> Option<Reservation> {
    reserve(rows, source, rows.exceeds_budget())
}

fn reserve(rows: &PendingRows, source: &RemoteCacheSource, large: bool) -> Option<Reservation> {
    Some(Reservation {
        permit: SLOT.try_acquire().ok()?,
        revision: source.revision()?,
        staged: match rows {
            PendingRows::Memory(rows) if large => Staged::write(rows),
            _ => None,
        },
    })
}

pub(in super::super) struct PublishingTranscript {
    pub(super) revision: String,
    pub(super) rows: PendingRows,
    pub(super) context_summary: AppContextHistorySummary,
    pub(super) usage: Arc<SessionUsageSnapshot>,
    prefix: std::sync::Mutex<Option<Prefix>>,
    _permit: SemaphorePermit<'static>,
}

// Exactly one owner: either the publisher finishing the old manifest or
// the append certified against that same revision. Never copy the inventory.
enum Prefix {
    Ready(super::PrefixIdentities),
    Staged(staged::StagedPrefix),
}

pub(crate) enum PendingRows {
    Memory(DisplayRows),
    Staged(Staged),
}

impl PendingRows {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Memory(rows) => rows.len(),
            Self::Staged(stage) => stage.len(),
        }
    }

    fn exceeds_budget(&self) -> bool {
        match self {
            Self::Memory(rows) => Staged::exceeds_budget(rows),
            Self::Staged(_) => true,
        }
    }

    pub(crate) fn into_full(self) -> anyhow::Result<Vec<super::AppTranscriptMessage>> {
        match self {
            Self::Memory(rows) => Ok(rows.into_full()),
            Self::Staged(stage) => stage
                .range(0..stage.len())
                .ok_or_else(|| anyhow::anyhow!("failed to read staged transcript")),
        }
    }

    /// Only stage the row shells. Even if the temporary file cannot be
    /// created, a caller never receives rows missing deferred bodies.
    pub(crate) fn stage_tools(
        rows: Vec<super::AppTranscriptMessage>,
        mut results: staged::ResultPages,
    ) -> anyhow::Result<Self> {
        let mut rows = DisplayRows::Full(rows);
        if results.is_empty() {
            return Ok(Self::Memory(rows));
        }
        if let Some(stage) = Staged::write_shells(&rows, &mut results) {
            return Ok(Self::Staged(stage));
        }
        let DisplayRows::Full(full) = &mut rows else {
            unreachable!()
        };
        for (index, (page, _)) in results {
            let tool = full
                .get_mut(index)
                .and_then(|row| row.tool.as_mut())
                .ok_or_else(|| anyhow::anyhow!("missing deferred tool card"))?;
            tool.result = Some(page.read(&tool.call_id)?);
        }
        Ok(Self::Memory(rows))
    }

    pub(super) fn for_cache(&self) -> cache::RowsRef<'_> {
        match self {
            Self::Memory(rows) => rows.for_cache(),
            Self::Staged(rows) => cache::RowsRef::Staged(rows),
        }
    }
}

impl PublishingTranscript {
    pub(super) fn new(
        reservation: Reservation,
        rows: PendingRows,
        context_summary: AppContextHistorySummary,
        usage: SessionUsageSnapshot,
        prefix: Option<super::PrefixIdentities>,
    ) -> Self {
        // A send may displace HEAD while the background upload is still in
        // flight. The original cursor then lives until the reader closes.
        let rows = if let Some(stage) = reservation.staged {
            drop(rows);
            crate::release_unused_allocator_pages();
            PendingRows::Staged(stage)
        } else {
            rows
        };
        Self {
            revision: reservation.revision,
            rows,
            context_summary,
            usage: Arc::new(usage),
            prefix: std::sync::Mutex::new(prefix.map(Prefix::Ready)),
            _permit: reservation.permit,
        }
    }

    pub(super) fn publishing(&self) -> bool {
        matches!(self.prefix.lock().unwrap().as_ref(), Some(Prefix::Ready(_)))
    }

    // A failed publisher may leave a long-lived cursor. Spill any unclaimed
    // certificate as before. Never hold the mutex across I/O. A concurrent
    // miss during staging is safe: the caller falls back to journal replay.
    pub(super) fn stage_unclaimed(&self) {
        let prefix = self.prefix.lock().unwrap().take();
        if let Some(Prefix::Ready(value)) = prefix {
            let staged = staged::StagedPrefix::write(value);
            *self.prefix.lock().unwrap() = staged.map(Prefix::Staged);
        }
    }

    pub(super) fn take_prefix(&self) -> Option<super::PrefixIdentities> {
        let prefix = self.prefix.lock().ok()?.take()?;
        match prefix {
            Prefix::Ready(value) => Some(value),
            Prefix::Staged(file) => file.read(),
        }
    }

    // An unavailable live stamp is not evidence that a different revision is current.
    pub(super) fn revision_is_current(store: &RemoteSessionStore, revision: &str) -> Option<bool> {
        Some(RemoteCacheSource::read(store)?.revision()? == revision)
    }

    pub(super) fn turns(&self) -> AppTranscriptTurns {
        let (total, user_rows) = match &self.rows {
            PendingRows::Memory(rows) => (rows.len(), rows.user_rows()),
            PendingRows::Staged(rows) => (rows.len(), rows.users.clone()),
        };
        AppTranscriptTurns {
            revision: self.revision.clone(),
            total,
            user_rows,
        }
    }

    pub(super) fn page(
        &self,
        window: crate::core::session_read_cache::TranscriptWindow,
    ) -> CachedTranscriptPage {
        let rows = match &self.rows {
            PendingRows::Staged(stage) => return stage.page(window, &self.revision),
            PendingRows::Memory(rows) => rows,
        };
        let total = rows.len();
        let mut range = window.range(total)?;
        match rows {
            DisplayRows::Full(rows) => window.bound_live_tail(rows, &mut range),
            DisplayRows::Text(rows) => window.bound_live_tail(rows, &mut range),
        }
        Ok(AppTranscriptPage {
            revision: self.revision.clone(),
            start: range.start,
            total,
            messages: rows.copy_range(range),
            base: None,
        })
    }
}

impl RemoteSessionStore {
    /// Metadata readers need the verified revision and their own small result,
    /// not the rendered rows or the publication permit during a storage RPC.
    pub(super) fn current_publishing_metadata<T>(
        &self,
        project: impl FnOnce(&PublishingTranscript) -> T,
    ) -> Option<T> {
        let (revision, value) = {
            let pending = self.publishing_transcript(None)?;
            (pending.revision.clone(), project(&pending))
        };
        PublishingTranscript::revision_is_current(self, &revision)?.then_some(value)
    }

    pub(super) fn publishing_transcript(
        &self,
        revision: Option<&str>,
    ) -> Option<Arc<PublishingTranscript>> {
        self.handles
            .publishing
            .lock()
            .unwrap()
            .as_ref()
            .filter(|pending| revision.is_none_or(|wanted| pending.revision == wanted))
            .cloned()
    }
}
