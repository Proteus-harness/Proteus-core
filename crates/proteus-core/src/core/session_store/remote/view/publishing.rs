//! Serve verified startup rows while their disposable disk index is being written.
use super::{
    AppContextHistorySummary, AppTranscriptPage, AppTranscriptTurns, CachedTranscriptPage,
    DisplayRows, RemoteCacheSource, RemoteSessionStore, SessionUsageSnapshot,
};
use std::sync::Arc;
use tokio::{
    runtime::Handle,
    sync::{Semaphore, SemaphorePermit},
};

// Only one large projection may outlive the startup call in this process.
// Readers of other sessions keep the ordinary synchronous publication path.
static SLOT: Semaphore = Semaphore::const_new(1);

pub(super) fn admit(
    rows: &DisplayRows,
    source: &RemoteCacheSource,
) -> Option<(Handle, SemaphorePermit<'static>, String)> {
    if rows.len() < 4_096 {
        return None;
    }
    let (permit, revision) = reserve(source)?;
    Some((Handle::try_current().ok()?, permit, revision))
}

pub(super) fn reserve(source: &RemoteCacheSource) -> Option<(SemaphorePermit<'static>, String)> {
    Some((SLOT.try_acquire().ok()?, source.revision()?))
}

pub(in super::super) struct PublishingTranscript {
    pub(super) revision: String,
    pub(super) rows: DisplayRows,
    pub(super) context_summary: AppContextHistorySummary,
    pub(super) usage: Arc<SessionUsageSnapshot>,
    _permit: SemaphorePermit<'static>,
}

impl PublishingTranscript {
    pub(super) fn new(
        revision: String,
        rows: DisplayRows,
        context_summary: AppContextHistorySummary,
        usage: SessionUsageSnapshot,
        permit: SemaphorePermit<'static>,
    ) -> Self {
        Self {
            revision,
            rows,
            context_summary,
            usage: Arc::new(usage),
            _permit: permit,
        }
    }

    // An unavailable live stamp is not evidence that a different revision is current.
    pub(super) fn revision_is_current(store: &RemoteSessionStore, revision: &str) -> Option<bool> {
        Some(RemoteCacheSource::read(store)?.revision()? == revision)
    }

    pub(super) fn turns(&self) -> AppTranscriptTurns {
        AppTranscriptTurns {
            revision: self.revision.clone(),
            total: self.rows.len(),
            user_rows: self.rows.user_rows(),
        }
    }

    pub(super) fn page(
        &self,
        window: crate::core::session_read_cache::TranscriptWindow,
    ) -> CachedTranscriptPage {
        let total = self.rows.len();
        let mut range = window.range(total)?;
        match &self.rows {
            DisplayRows::Full(rows) => window.bound_live_tail(rows, &mut range),
            DisplayRows::Text(rows) => window.bound_live_tail(rows, &mut range),
        }
        Ok(AppTranscriptPage {
            revision: self.revision.clone(),
            start: range.start,
            total,
            messages: self.rows.copy_range(range),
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
