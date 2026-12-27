use super::*;
use anyhow::Context;
use proteus_contracts::{
    contracts::{
        ExecutionAttribution, SessionStorageFailure, StorageBlobRef, StorageCommit,
        StorageCommitAck, StorageMetadataDocument, StorageRecordAttribution, StorageResumeState,
        StorageRevision, StorageSnapshot, StorageWriterLease,
    },
    domain::new_record_id,
    storage::journal::{HistoryMutated, HistoryMutationKind, JournalEntry, JournalRecord},
};
use proteus_module_protocol::v1::ComponentFailure;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    core::history_requires_full_display,
    process_adapters::{ProcessInvocationError, ProcessInvocationFailure},
};

use super::{
    snapshot::{DisplayRecordWriter, DisplayRecords, is_display_kind},
    view::{CommittedDisplay, SealedDisplayCapture},
};

#[cfg(test)]
mod tests;

struct DisplayCapture {
    start: StorageSnapshot,
    records: DisplayRecordWriter,
}

struct DraftMetadata {
    operation_id: uuid::Uuid,
    document: StorageMetadataDocument,
}

fn process_failure(error: &anyhow::Error) -> Option<&ProcessInvocationFailure> {
    error
        .downcast_ref::<ProcessInvocationError>()
        .map(ProcessInvocationError::failure)
}

fn invalid_writer_lease(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SessionStorageFailure>()
        == Some(&SessionStorageFailure::InvalidWriterLease)
}

fn lease_lost(error: &anyhow::Error) -> bool {
    invalid_writer_lease(error)
        || matches!(
            process_failure(error),
            Some(ProcessInvocationFailure::ComponentLost(_))
        )
}

pub(super) struct RemoteWriter {
    service: StorageService,
    session: proteus_contracts::contracts::SessionLocator,
    lease: Option<StorageWriterLease>,
    revision: StorageRevision,
    retired: bool,
    display_capture: Option<DisplayCapture>,
    display_writer_live: Arc<AtomicBool>,
    draft_metadata: Option<HashMap<String, DraftMetadata>>,
    promoted_etags: HashMap<String, (String, String)>,
}

// A newly opened read handle and a live runtime can address the same session.
pub(super) struct SessionHandles {
    writer: Arc<tokio::sync::Mutex<RemoteWriter>>,
    display_writer_live: Arc<AtomicBool>,
    pub(super) publishing: std::sync::Mutex<Option<Arc<view::PublishingTranscript>>>,
    pub(super) context_counts: view::ContextCountMemo,
    // No result lives here. Only competing cold HTTP display repairs use this lock.
    #[cfg(unix)]
    pub(super) display_repair: std::sync::OnceLock<Arc<tokio::sync::Mutex<()>>>,
}

// Detached probes own the admission key, not a writer or lease. The key
// persists across canceled readers dropping and reopening their handles.
type DisplayProbeKey = (usize, proteus_contracts::contracts::SessionLocator);
type DisplayProbeSet = std::sync::Mutex<std::collections::HashSet<DisplayProbeKey>>;
static DISPLAY_PROBES: std::sync::LazyLock<DisplayProbeSet> =
    std::sync::LazyLock::new(Default::default);

struct ActiveDisplayProbe(DisplayProbeKey);

impl ActiveDisplayProbe {
    fn try_start(key: DisplayProbeKey) -> Option<Self> {
        let admitted = DISPLAY_PROBES
            .lock()
            .expect("display probe registry poisoned")
            .insert(key.clone());
        admitted.then(|| Self(key))
    }
}

impl Drop for ActiveDisplayProbe {
    fn drop(&mut self) {
        DISPLAY_PROBES
            .lock()
            .expect("display probe registry poisoned")
            .remove(&self.0);
    }
}

pub(super) fn shared_handles(
    service: &StorageService,
    session: &proteus_contracts::contracts::SessionLocator,
) -> Arc<SessionHandles> {
    use crate::weak_registry::WeakRegistry;
    use std::sync::{Mutex, OnceLock};
    type Key = (usize, proteus_contracts::contracts::SessionLocator);
    static WRITERS: OnceLock<Mutex<WeakRegistry<Key, SessionHandles>>> = OnceLock::new();
    let mut writers = WRITERS
        .get_or_init(Default::default)
        .lock()
        .expect("storage writer registry poisoned");
    let key = (Arc::as_ptr(service) as *const () as usize, session.clone());
    if let Some(writer) = writers.get(&key) {
        return writer;
    }
    writers.insert_new(key, || {
        let writer = RemoteWriter::new(service.clone(), session.clone());
        Arc::new(SessionHandles {
            display_writer_live: writer.display_writer_live.clone(),
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            publishing: Default::default(),
            context_counts: Default::default(),
            #[cfg(unix)]
            display_repair: Default::default(),
        })
    })
}

impl RemoteWriter {
    pub(super) fn new(
        service: StorageService,
        session: proteus_contracts::contracts::SessionLocator,
    ) -> Self {
        Self {
            service,
            session,
            lease: None,
            revision: StorageRevision::default(),
            retired: false,
            display_capture: None,
            display_writer_live: Arc::new(AtomicBool::new(false)),
            draft_metadata: None,
            promoted_etags: HashMap::new(),
        }
    }

    fn begin_live_display_capture(&mut self, capture: DisplayCapture) {
        debug_assert!(self.lease.is_some() && self.display_capture.is_none());
        self.display_capture = Some(capture);
        self.display_writer_live.store(true, Ordering::Release);
    }

    fn take_display_capture(&mut self) -> Option<DisplayCapture> {
        self.display_writer_live.store(false, Ordering::Release);
        self.display_capture.take()
    }

    fn clear_lease(&mut self) {
        self.take_display_capture();
        self.lease = None;
    }

    async fn acquire(&mut self) -> Result<StorageWriterLease> {
        ensure!(!self.retired, "session writer has been retired");
        let mut lease = match &self.lease {
            Some(lease) => lease.clone(),
            None => self.acquire_lease().await?,
        };
        match self.promote_draft_metadata(&lease).await {
            Err(error) if lease_lost(&error) => {
                lease = self.acquire_lease().await?;
                self.promote_draft_metadata(&lease).await?;
            }
            result => result?,
        }
        Ok(lease)
    }

    async fn promote_draft_metadata(&mut self, lease: &StorageWriterLease) -> Result<()> {
        if let Some(pending) = &mut self.draft_metadata {
            while let Some((key, draft)) = pending.iter().next() {
                let saved = Self::write_metadata_request(
                    &self.service,
                    Request::CompareExchangeMetadata {
                        lease: lease.clone(),
                        operation_id: draft.operation_id,
                        key: key.clone(),
                        expected_etag: None,
                        value: Some(draft.document.value.clone()),
                    },
                )
                .await?
                .context("storage did not return the promoted metadata")?;
                self.promoted_etags
                    .insert(key.clone(), (draft.document.etag.clone(), saved.etag));
                let key = key.clone();
                pending.remove(&key);
            }
            self.draft_metadata = None;
        }
        Ok(())
    }

    async fn acquire_lease(&mut self) -> Result<StorageWriterLease> {
        self.take_display_capture();
        match self
            .service
            .execute(Request::AcquireWriter {
                session: self.session.clone(),
            })
            .await?
        {
            Response::Writer { lease, revision } => {
                ensure!(
                    lease.session == self.session,
                    "storage writer belongs to a different session"
                );
                self.revision = revision;
                self.lease = Some(lease.clone());
                Ok(lease)
            }
            _ => bail!("storage returned an unexpected writer response"),
        }
    }

    async fn write_metadata_request(
        service: &StorageService,
        request: Request,
    ) -> Result<Option<StorageMetadataDocument>> {
        match service.execute(request).await? {
            Response::Metadata { document } => Ok(document),
            _ => bail!("storage returned an unexpected metadata write response"),
        }
    }

    async fn read_state(
        &mut self,
        request: impl Fn(StorageWriterLease) -> Request,
    ) -> Result<Response> {
        self.read_state_with_history(request, &[]).await
    }

    async fn read_state_with_history(
        &mut self,
        request: impl Fn(StorageWriterLease) -> Request,
        local: &[CanonicalMessage],
    ) -> Result<Response> {
        let lease = self.acquire().await?;
        match self
            .service
            .execute_with_history(request(lease), local)
            .await
        {
            Err(error) if lease_lost(&error) => {
                self.clear_lease();
                let lease = self.acquire().await?;
                self.service
                    .execute_with_history(request(lease), local)
                    .await
            }
            result => result,
        }
    }

    fn seal_display_records(
        &mut self,
    ) -> Option<(StorageSnapshot, StorageWriterLease, DisplayRecords)> {
        let capture = self.take_display_capture()?;
        if self.revision == capture.start.revision {
            return None;
        }
        let lease = self.lease.clone()?;
        // A vetoed or failed stage cannot publish an append.
        Some((capture.start, lease, capture.records.finish()?))
    }

    async fn display_source(&self) -> Option<StorageSnapshot> {
        // Display capture is optional. A canceled waiter's probe may still
        // own a pin; do not enqueue another probe while it releases that pin.
        let service = self.service.clone();
        let active = ActiveDisplayProbe::try_start((
            Arc::as_ptr(&service) as *const () as usize,
            self.session.clone(),
        ))?;
        let revision = self.revision;
        // The caller can stop waiting before either RPC has been acknowledged.
        // The admitted snapshot probe owns its matching release independently,
        // without retaining the conversation's writer lock.
        tokio::spawn(async move {
            let session = &active.0.1;
            let Response::Snapshot { snapshot } = service
                .execute(Request::OpenSnapshot {
                    session: session.clone(),
                })
                .await
                .ok()?
            else {
                return None;
            };
            service
                .execute(Request::ReleaseSnapshot {
                    snapshot: snapshot.clone(),
                })
                .await
                .ok()?;
            (&snapshot.session == session && snapshot.revision == revision).then_some(snapshot)
        })
        .await
        .ok()
        .flatten()
    }

    async fn commit_with_recovery(&mut self, request: &mut Request) -> Result<StorageCommitAck> {
        let Request::Commit { commit } = &*request else {
            unreachable!("request is always a commit");
        };
        let expected = commit.expected;
        let operation_id = commit.operation_id;
        let kind = commit.entry.kind();
        let mut can_retry = true;
        loop {
            let original = match self.service.execute_borrowed(request).await {
                Ok(Response::Committed { ack }) => return Ok(ack),
                Ok(_) => bail!("storage returned an unexpected commit response"),
                Err(error) => error,
            };
            if lease_lost(&original) {
                self.clear_lease();
            } else {
                self.take_display_capture();
            }
            let (detail, retry) = if can_retry && invalid_writer_lease(&original) {
                // The storage writer rejects a stale token before appending.
                // The newly acquired writer must still confirm the expected revision.
                ("writer lease rejected".into(), true)
            } else {
                // Transport loss does not establish rollback. Reconcile this
                // operation before considering another submission of its record.
                let status = self
                    .service
                    .execute(Request::CommitStatus {
                        session: self.session.clone(),
                        operation_id,
                    })
                    .await;
                match status {
                    Ok(Response::CommitStatus { ack: Some(ack) }) => return Ok(ack),
                    Ok(Response::CommitStatus { ack: None }) => (
                        "operation not found".into(),
                        can_retry
                            && matches!(
                                process_failure(&original),
                                Some(ProcessInvocationFailure::ComponentLost(
                                    ComponentFailure::CancelGrace
                                ))
                            ),
                    ),
                    Ok(_) => ("unexpected status response".into(), false),
                    Err(error) => (format!("{error:#}"), false),
                }
            };
            let detail = if retry {
                // The durable lease generation can survive a worker restart.
                // Require a fresh token and keep the original commit intact.
                let Request::Commit { commit } = request else {
                    unreachable!("request is always a commit");
                };
                match self.acquire().await {
                    Ok(lease) if self.revision == expected && lease.token != commit.lease.token => {
                        commit.lease = lease;
                        can_retry = false;
                        continue;
                    }
                    Ok(_) if self.revision != expected => format!(
                        "{detail}; writer revision changed from {expected:?} to {:?}",
                        self.revision
                    ),
                    Ok(_) => format!("{detail}; writer did not renew its token"),
                    Err(error) => format!("{detail}; could not renew writer: {error:#}"),
                }
            } else {
                detail
            };
            return Err(original.context(format!(
                "storage commit outcome was not acknowledged ({kind:?}, status: {detail})"
            )));
        }
    }

    async fn commit(
        &mut self,
        attribution: StorageRecordAttribution,
        entry: JournalEntry,
    ) -> Result<JournalRecord> {
        let lease = self.acquire().await?;
        let operation_id = new_record_id();
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
            .try_into()?;
        let mut request = Request::Commit {
            commit: StorageCommit {
                lease,
                operation_id,
                expected: self.revision,
                timestamp_ms,
                attribution,
                entry,
            },
        };
        let ack = self.commit_with_recovery(&mut request).await?;
        let Request::Commit { commit } = request else {
            unreachable!("request is always a commit");
        };
        commit.validate_acknowledgement(&ack)?;
        // The validated ACK owns the record used by capture and publication.
        drop(commit);
        let kind = ack.record.entry.kind();
        self.revision = ack.revision;
        if let Some(capture) = &mut self.display_capture
            && is_display_kind(kind)
        {
            if let JournalEntry::HistoryMutated(mutation) = &ack.record.entry
                && history_requires_full_display(mutation)
            {
                // Retain capture ownership for readers, not the unpublishable stage.
                capture.records.discard();
            } else {
                capture.records.push(&ack.record);
            }
        }
        if matches!(
            &ack.record.entry,
            JournalEntry::TurnSettled(_) | JournalEntry::HistoryMutated(HistoryMutated { .. })
        ) {
            super::catalog::notify_update();
        }
        Ok(ack.record)
    }
}

impl Drop for RemoteWriter {
    fn drop(&mut self) {
        self.take_display_capture();
        let Some(lease) = self.lease.take() else {
            return;
        };
        // A store without a writer never dispatches release or acquires a lease.
        let _ = self
            .service
            .execute_blocking(Request::ReleaseWriter { lease });
    }
}

impl RemoteSessionStore {
    pub(crate) async fn defer_new_session_metadata(&self) {
        if self.created_root.is_some() {
            self.handles.writer.lock().await.draft_metadata = Some(HashMap::new());
        }
    }

    pub(super) async fn draft_metadata(
        &self,
        key: &str,
    ) -> Option<Option<StorageMetadataDocument>> {
        let writer = self.handles.writer.lock().await;
        let pending = writer.draft_metadata.as_ref()?;
        // A promotion may already have written some keys before a storage error.
        if writer.promoted_etags.contains_key(key) {
            return None;
        }
        Some(pending.get(key).map(|draft| draft.document.clone()))
    }
    // A running turn already has a current usage projection. Its published
    // display page is generally one or more commits behind.
    pub(crate) fn has_live_display_writer(&self) -> bool {
        // The writer alone publishes its capture transitions. A busy mutex
        // neither proves a live capture nor makes an existing one disappear.
        self.handles.display_writer_live.load(Ordering::Acquire)
    }

    pub(super) fn read_usage_summary_blocking(
        &self,
        query: &crate::contracts::UsageSummaryQuery,
        unchanged: impl FnOnce(&view::RemoteCacheSource) -> bool,
    ) -> Result<(
        view::RemoteCacheSource,
        Option<crate::contracts::UsageSummary>,
    )> {
        // Fence only a live writer against advancing between pin and read.
        let writer = self
            .has_live_display_writer()
            .then(|| self.handles.writer.blocking_lock());
        let pin = self.snapshot()?;
        let source = view::RemoteCacheSource::from_cursor(pin.cursor());
        let totals = (!unchanged(&source))
            .then(|| {
                self.service
                    .read_usage_summary_blocking(pin.descriptor(), query)
            })
            .transpose();
        drop(writer);
        Ok((source, totals?))
    }

    pub(super) fn read_current_usage_blocking(
        &self,
    ) -> Result<(crate::domain::SessionUsageSnapshot, view::RemoteCacheSource)> {
        // Keep the current snapshot at the writer's revision through the
        // read. An append between the two requests would force a historical
        // journal replay for a statistic that only asks for the current tip.
        let writer = self.handles.writer.blocking_lock();
        let snapshot = self.snapshot()?;
        let response = self.request(Request::ReadUsage {
            snapshot: snapshot.descriptor().clone(),
        });
        drop(writer);
        match response? {
            Response::Usage { usage } => Ok((
                usage,
                view::RemoteCacheSource::from_cursor(snapshot.cursor()),
            )),
            _ => bail!("storage returned an unexpected usage response"),
        }
    }

    #[cfg(test)]
    pub(crate) async fn pause_writes_for_test(&self) -> impl Send + 'static {
        self.handles.writer.clone().lock_owned().await
    }

    async fn transaction<T: Send + 'static>(
        &self,
        operation: impl for<'a> FnOnce(
            &'a mut RemoteWriter,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>,
        > + Send
        + 'static,
    ) -> Result<T> {
        let mut writer = self.handles.writer.clone().lock_owned().await;
        // Admission transfers ownership to this task. Caller cancellation stops
        // waiting while the admitted persistence transaction finishes/reconciles.
        tokio::spawn(async move { operation(&mut writer).await }).await?
    }

    pub(crate) async fn begin_display_capture(&self) -> Option<view::RemoteCacheSource> {
        let mut writer = self.handles.writer.lock().await;
        writer.take_display_capture();
        if writer.lease.is_some()
            && let Some(records) = DisplayRecordWriter::new()
            && let Some(start) = writer.display_source().await
        {
            writer.begin_live_display_capture(DisplayCapture {
                start: start.clone(),
                records,
            });
            return Some(view::RemoteCacheSource { snapshot: start });
        }
        None
    }

    pub(crate) async fn defer_display_capture(&self) -> Option<SealedDisplayCapture> {
        let mut writer = self.handles.writer.lock().await;
        let (start, lease, records) = writer.seal_display_records()?;
        let end = writer.display_source().await?;
        Some(SealedDisplayCapture {
            local: Default::default(),
            start,
            end,
            lease,
            records,
        })
    }

    // Called on the display blocking pool. A fixed snapshot can be read even
    // after hibernation, without resuming or monopolizing the execution writer.
    pub(super) fn hydrate_display_capture(
        &self,
        sealed: SealedDisplayCapture,
        base: &view::RemoteCacheSource,
    ) -> Option<CommittedDisplay> {
        let SealedDisplayCapture {
            local,
            start,
            end,
            lease,
            records,
        } = sealed;
        let expected = view::RemoteCacheSource { snapshot: end };
        let unchanged = || {
            self.handles.writer.try_lock().is_ok_and(|writer| {
                writer.lease.as_ref() == Some(&lease)
                    && writer.revision == expected.snapshot.revision
                    && writer.display_capture.is_none()
            })
        };
        if !unchanged() {
            return None;
        }
        let mut snapshot = self.snapshot().ok()?;
        let end = snapshot.descriptor().clone();
        if !expected.matches_snapshot_source(&end) {
            return None;
        }
        let (start, records) = if base.matches_snapshot_source(&start) {
            (start, records)
        } else {
            // An earlier projection lost the race to this turn. Read only
            // the verified gap, without taking the writer away from a sender.
            if base.snapshot.revision.session_seq >= start.revision.session_seq {
                return None;
            }
            drop(records);
            let records = snapshot.verified_display_suffix(base)?;
            if !unchanged() {
                return None;
            }
            (base.snapshot.clone(), records)
        };
        // Pin a live seed only now. An expired hint takes the same fixed
        // snapshot read without a local prefix, not a different source.
        let local = local.resolve();
        let response = self
            .service
            .execute_blocking_with_history(
                Request::ReadConversation {
                    snapshot: end.clone(),
                    point: StorageHistoryPoint::Current,
                },
                local.as_deref().map(Vec::as_slice).unwrap_or_default(),
            )
            .ok()?;
        drop(local);
        let Response::Conversation { conversation } = response else {
            return None;
        };
        if conversation.revision != end.revision || !unchanged() {
            return None;
        }
        let Response::Usage { usage } = self
            .request(Request::ReadUsage {
                snapshot: end.clone(),
            })
            .ok()?
        else {
            return None;
        };
        unchanged().then_some(CommittedDisplay {
            start,
            end,
            conversation,
            usage,
            records,
        })
    }

    pub async fn append_journal_entry(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        entry: JournalEntry,
    ) -> Result<JournalRecord> {
        self.transaction(move |writer| {
            let owner = StorageRecordAttribution {
                execution_id: None,
                thread_id: Some(thread_id),
                turn_id,
            };
            Box::pin(writer.commit(owner, entry))
        })
        .await
    }
    pub async fn append_execution_journal_entry(
        &self,
        attribution: ExecutionAttribution,
        entry: JournalEntry,
    ) -> Result<JournalRecord> {
        let (thread_id, turn_id) = match attribution.agent {
            Some(agent) => {
                ensure!(
                    agent.session_id == self.session_id(),
                    "execution attribution belongs to another session"
                );
                (Some(agent.thread_id), Some(agent.turn_id))
            }
            None => (None, None),
        };
        self.transaction(move |writer| {
            let owner = StorageRecordAttribution {
                execution_id: Some(attribution.execution_id),
                thread_id,
                turn_id,
            };
            Box::pin(writer.commit(owner, entry))
        })
        .await
    }
    pub(super) async fn mutate_history(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        messages: Vec<CanonicalMessage>,
        (mutation, expected): (HistoryMutationKind, Option<u64>),
        compaction: Option<HistoryCompactionReport>,
        tool_results: Vec<proteus_contracts::contracts::WorkflowToolResultBinding>,
    ) -> Result<()> {
        self.transaction(move |writer| {
            Box::pin(async move {
                writer.acquire().await?;
                let previous_revision = writer.revision.history_revision;
                ensure!(
                    expected.is_none_or(|rev| rev == previous_revision),
                    "history changed before checkpoint append"
                );
                let entry = JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision,
                    new_revision: previous_revision
                        .checked_add(1)
                        .ok_or_else(|| anyhow!("history revision overflow"))?,
                    mutation,
                    messages,
                    compaction,
                    tool_results,
                });
                writer
                    .commit(
                        StorageRecordAttribution {
                            execution_id: None,
                            thread_id: Some(thread_id),
                            turn_id,
                        },
                        entry,
                    )
                    .await?;
                Ok(())
            })
        })
        .await
    }
    pub(crate) async fn append_checkpoint_suffix(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        revision: u64,
        suffix: &[CanonicalMessage],
    ) -> Result<()> {
        self.mutate_history(
            thread_id,
            Some(turn_id),
            suffix.to_vec(),
            (HistoryMutationKind::Append, Some(revision)),
            None,
            vec![],
        )
        .await
    }
    pub(crate) async fn checkpoint_history(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        messages: Vec<CanonicalMessage>,
        compaction: Option<HistoryCompactionReport>,
        tool_results: Vec<proteus_contracts::contracts::WorkflowToolResultBinding>,
    ) -> Result<()> {
        self.mutate_history(
            thread_id,
            Some(turn_id),
            messages,
            (HistoryMutationKind::Checkpoint, None),
            compaction,
            tool_results,
        )
        .await
    }
    pub(crate) async fn checkpoint_history_suffix(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        revision: u64,
        mutation: HistoryMutationKind,
        messages: &[CanonicalMessage],
        tool_results: Vec<proteus_contracts::contracts::WorkflowToolResultBinding>,
    ) -> Result<()> {
        self.mutate_history(
            thread_id,
            Some(turn_id),
            messages.to_vec(),
            (mutation, Some(revision)),
            None,
            tool_results,
        )
        .await
    }
    pub(crate) async fn history_revision(&self) -> Result<u64> {
        let writer = self.handles.writer.lock().await;
        if writer.lease.is_some() {
            return Ok(writer.revision.history_revision);
        }
        drop(writer);
        Ok(self.snapshot()?.descriptor().revision.history_revision)
    }
    pub(crate) async fn prepare_resume_state(&self) -> Result<StorageResumeState> {
        #[cfg(unix)]
        let dir = self.session_dir().to_owned();
        self.transaction(move |writer| {
            Box::pin(async move {
                #[cfg(unix)]
                let response = if writer.service.supports_resume_prefix() {
                    // Read in parallel with admission, never before taking the
                    // writer mutex. A lease retry always uses ordinary resume.
                    let id = writer.session.session_id;
                    let local = tokio::task::spawn_blocking(move || {
                        proteus_contracts::contracts::session_storage::resume_prefix::LocalPrefix::read(&dir, id).ok()
                    });
                    let lease = writer.acquire().await?;
                    let reply = match local.await.ok().flatten() {
                        Some(prefix) => writer.service.execute_resume_with_prefix(Request::Resume {lease}, prefix).await,
                        None => writer.service.execute(Request::Resume {lease}).await,
                    };
                    match reply {
                        Err(error) if lease_lost(&error) => {
                            writer.clear_lease();
                            let lease = writer.acquire().await?;
                            writer.service.execute(Request::Resume {lease}).await?
                        }
                        result => result?,
                    }
                } else { writer.read_state(|lease| Request::Resume {lease}).await? };
                #[cfg(not(unix))]
                let response = writer.read_state(|lease| Request::Resume {lease}).await?;
                match response {
                    Response::Resumed { state } => {
                        writer.revision = state.conversation.revision;
                        Ok(state)
                    }
                    _ => bail!("storage returned an unexpected resume response"),
                }
            })
        })
        .await
    }
    pub(crate) async fn execution_state(
        &self,
    ) -> Result<(
        u64,
        Vec<proteus_contracts::contracts::WorkflowHistoryInterruption>,
        Option<usize>,
        Option<crate::contracts::ModelSteps>,
    )> {
        self.transaction(|writer| {
            Box::pin(async move {
                match writer
                    .read_state(|lease| Request::ReadExecutionState { lease })
                    .await?
                {
                    Response::ExecutionState {
                        revision,
                        interrupted_turns,
                        explicit_history_prefix_len,
                        model_steps,
                    } => {
                        writer.revision = revision;
                        Ok((
                            revision.history_revision,
                            interrupted_turns,
                            explicit_history_prefix_len,
                            model_steps,
                        ))
                    }
                    _ => bail!("storage returned an unexpected execution state"),
                }
            })
        })
        .await
    }
    #[cfg(test)]
    pub(crate) async fn committed_history(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<(Vec<CanonicalMessage>, usize)> {
        self.committed_history_with_local(thread_id, turn_id, Default::default())
            .await
    }

    pub(crate) async fn committed_history_with_local(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        local: Arc<Vec<CanonicalMessage>>,
    ) -> Result<(Vec<CanonicalMessage>, usize)> {
        self.transaction(move |writer| {
            Box::pin(async move {
                match writer
                    .read_state_with_history(
                        |lease| Request::ReadCommittedTurn {
                            lease,
                            thread_id,
                            turn_id,
                        },
                        &local,
                    )
                    .await?
                {
                    Response::CommittedTurn { state } => {
                        writer.revision = state.revision;
                        Ok((state.messages, state.changed_compactions))
                    }
                    _ => bail!("storage returned an unexpected committed history response"),
                }
            })
        })
        .await
    }
    pub(crate) async fn model_context_before_turn(
        &self,
        turn_id: TurnId,
    ) -> Result<Vec<proteus_contracts::contracts::ModelContextObservation>> {
        self.transaction(move |writer| {
            Box::pin(async move {
                match writer
                    .read_state(|lease| Request::ReadWriterModelContextBeforeTurn {
                        lease,
                        turn_id,
                    })
                    .await?
                {
                    Response::ModelContext { observations } => Ok(observations),
                    _ => bail!("storage returned an unexpected model context response"),
                }
            })
        })
        .await
    }

    pub(crate) async fn hibernate_writer(&self) -> Result<()> {
        self.transaction(|writer| {
            Box::pin(async move {
                let Some(lease) = writer.lease.clone() else {
                    return Ok(());
                };
                match writer
                    .service
                    .execute(Request::HibernateWriter { lease })
                    .await
                {
                    Ok(Response::Done) => Ok(()),
                    Ok(_) => bail!("storage returned an unexpected hibernation response"),
                    // The request is specific to an existing writer lease.
                    // Nothing at this lease can be released after a definite
                    // missing-session or invalid-lease refusal.
                    Err(error)
                        if matches!(
                            error.downcast_ref::<SessionStorageFailure>(),
                            Some(
                                SessionStorageFailure::MissingSession
                                    | SessionStorageFailure::InvalidWriterLease
                            )
                        ) =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            })
        })
        .await
    }
    pub(crate) async fn put_blob(
        &self,
        data_base64: String,
        expected: StorageBlobRef,
    ) -> Result<(String, PathBuf)> {
        self.transaction(move |writer| {
            Box::pin(async move {
                let lease = writer.acquire().await?;
                match writer
                    .service
                    .execute(Request::PutBlob {
                        lease,
                        operation_id: uuid::Uuid::new_v4(),
                        data_base64,
                        expected,
                    })
                    .await?
                {
                    Response::Blob {
                        blob,
                        local_path: Some(path),
                    } => Ok((blob.sha256, path)),
                    _ => bail!("storage did not return a model-readable image location"),
                }
            })
        })
        .await
    }

    pub(crate) async fn write_metadata(&self, key: &str, value: serde_json::Value) -> Result<()> {
        let previous = self.read_metadata_document(key).await?;
        self.compare_exchange_metadata(key.to_owned(), previous.map(|doc| doc.etag), Some(value))
            .await?;
        Ok(())
    }
    pub(crate) async fn compare_exchange_metadata(
        &self,
        key: String,
        expected_etag: Option<String>,
        value: Option<serde_json::Value>,
    ) -> Result<Option<StorageMetadataDocument>> {
        let reserved = self.created_root.is_some();
        self.transaction(move |writer| {
            Box::pin(async move {
                ensure!(!writer.retired, "session writer has been retired");
                let operation_id = uuid::Uuid::new_v4();
                // Only an ordinary reservation needs its first writer to
                // materialize the session. Drafts and resumed stores share
                // the same lease-free request.
                if writer.lease.is_none() && (writer.draft_metadata.is_some() || !reserved) {
                    let request = Request::CompareExchangeSessionMetadata {
                        session: writer.session.clone(),
                        operation_id,
                        key,
                        expected_etag,
                        value,
                    };
                    let Some(pending) = &mut writer.draft_metadata else {
                        return RemoteWriter::write_metadata_request(&writer.service, request)
                            .await;
                    };
                    request.validate()?;
                    let Request::CompareExchangeSessionMetadata {
                        session,
                        key,
                        expected_etag,
                        value,
                        ..
                    } = request
                    else {
                        unreachable!("request is always a session metadata update");
                    };
                    drop(session);
                    let actual = pending.get(&key).map(|draft| &draft.document.etag);
                    ensure!(actual == expected_etag.as_ref(), "metadata etag conflict");
                    let document = value.map(|value| StorageMetadataDocument {
                        etag: operation_id.to_string(),
                        value,
                    });
                    if let Some(document) = &document {
                        pending.insert(
                            key,
                            DraftMetadata {
                                operation_id,
                                document: document.clone(),
                            },
                        );
                    } else {
                        pending.remove(&key);
                    }
                    return Ok(document);
                }
                let lease = writer.acquire().await?;
                // A CAS prepared just before the first write can still name the
                // draft version. An intervening storage write invalidates it.
                let expected_etag =
                    expected_etag.map(|etag| match writer.promoted_etags.get(&key) {
                        Some((draft, saved)) if *draft == etag => saved.clone(),
                        _ => etag,
                    });
                let result = RemoteWriter::write_metadata_request(
                    &writer.service,
                    Request::CompareExchangeMetadata {
                        lease,
                        operation_id,
                        key: key.clone(),
                        expected_etag,
                        value,
                    },
                )
                .await?;
                writer.promoted_etags.remove(&key);
                Ok(result)
            })
        })
        .await
    }
    pub(super) async fn delete(&self, owned: bool) -> Result<()> {
        self.transaction(move |writer| {
            Box::pin(async move {
                ensure!(
                    owned || writer.lease.is_none(),
                    "session has an active local writer"
                );
                if writer.lease.is_none() && writer.draft_metadata.take().is_some() {
                    writer.take_display_capture();
                    writer.retired = true;
                    return Ok(());
                }
                let lease = writer.acquire().await?;
                match writer
                    .service
                    .execute(Request::Delete {
                        lease,
                        operation_id: uuid::Uuid::new_v4(),
                    })
                    .await?
                {
                    Response::Done => {
                        writer.clear_lease();
                        writer.retired = true;
                        super::catalog::notify_update();
                        Ok(())
                    }
                    _ => bail!("storage returned an unexpected deletion response"),
                }
            })
        })
        .await
    }
}
