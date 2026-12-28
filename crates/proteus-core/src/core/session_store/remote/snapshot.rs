//! Fixed-prefix typed cursors over the selected service, never filesystem paths.
use super::*;
use proteus_contracts::{
    contracts::{StorageConversation, StorageHistoryPoint, StorageResumeState, StorageSnapshot},
    storage::journal::{JournalKind, JournalRecord},
};
use serde::{Deserialize, Serialize};

mod display_records;
pub(super) use display_records::DisplayRecordWriter;
pub(crate) use display_records::{
    DisplayRecords, StagedRenderRecord, StagedTextRow, is_display_kind,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteJournalCursor {
    pub(crate) snapshot: StorageSnapshot,
}
impl RemoteJournalCursor {
    pub(crate) fn last_session_seq(&self) -> u64 {
        self.snapshot.revision.session_seq
    }
}

pub(crate) struct RemoteJournalSnapshot {
    store: RemoteSessionStore,
    snapshot: StorageSnapshot,
    display_records: Option<DisplayRecords>,
    display_only: bool,
}
impl std::fmt::Debug for RemoteJournalSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalReadSnapshot")
            .field("snapshot", &self.snapshot)
            .finish()
    }
}
impl RemoteJournalSnapshot {
    pub(crate) fn open(store: RemoteSessionStore) -> Result<Self> {
        let snapshot = match store.request(Request::OpenSnapshot {
            session: store.descriptor.session.clone(),
        })? {
            Response::Snapshot { snapshot } => snapshot,
            _ => bail!("storage returned an unexpected snapshot response"),
        };
        ensure!(
            snapshot.session == store.descriptor.session,
            "storage snapshot belongs to another session"
        );
        Ok(Self {
            store,
            snapshot,
            display_records: None,
            display_only: false,
        })
    }
    pub(crate) fn descriptor(&self) -> &StorageSnapshot {
        &self.snapshot
    }
    pub(crate) fn cursor(&self) -> RemoteJournalCursor {
        RemoteJournalCursor {
            snapshot: self.snapshot.clone(),
        }
    }
    pub(crate) fn conversation(&self, point: StorageHistoryPoint) -> Result<StorageConversation> {
        match self.store.request(Request::ReadConversation {
            snapshot: self.snapshot.clone(),
            point,
        })? {
            Response::Conversation { conversation } => Ok(conversation),
            _ => bail!("storage returned an unexpected conversation response"),
        }
    }
    pub(crate) fn scan(&mut self, consume: impl FnMut(JournalRecord) -> Result<()>) -> Result<()> {
        ensure!(!self.display_only, "cannot replay a display snapshot");
        self.scan_from(0, |_| true, consume)
    }
    pub(crate) fn take_staged_causal_roots(
        &mut self,
    ) -> Option<(
        std::collections::HashMap<TurnId, crate::domain::ThreadId>,
        bool,
    )> {
        let records = self.display_records.as_mut()?;
        Some((records.take_causal_roots()?, records.is_single_record()))
    }

    pub(crate) fn staged_text_append_rows(&self) -> Option<usize> {
        self.display_records.as_ref()?.text_append_rows
    }

    pub(crate) fn staged_text_append_counts(&self) -> Option<(usize, usize)> {
        self.display_records.as_ref()?.text_append_counts()
    }

    pub(crate) fn scan_display(
        &mut self,
        consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        match &mut self.display_records {
            Some(records) => records.scan(consume),
            None => self.scan_from(0, is_display_kind, consume),
        }
    }
    pub(crate) fn scan_display_witnessing_large_tool_results(
        &mut self,
        consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        match &mut self.display_records {
            Some(records) => records.scan_witnessing_large_tool_results(consume),
            None => self.scan_from(0, is_display_kind, consume),
        }
    }

    pub(crate) fn scan_display_skipping_witnessed_tool_results(
        &mut self,
        consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        match &mut self.display_records {
            Some(records) => records.scan_skipping_witnessed_tool_results(consume),
            None => self.scan_from(0, is_display_kind, consume),
        }
    }

    pub(crate) fn scan_display_capturing_prefix(
        &mut self,
        text_appends: bool,
        mut consume: impl FnMut(StagedRenderRecord) -> Result<()>,
    ) -> Result<()> {
        match &mut self.display_records {
            Some(records) => records.scan_capturing_prefix(text_appends, consume),
            None => self.scan_from(0, is_display_kind, |record| {
                consume(StagedRenderRecord::Journal(record))
            }),
        }
    }

    pub(super) fn scan_display_prefix(&mut self) -> Result<super::view::PrefixIdentities> {
        if let Some(records) = &mut self.display_records {
            return records.scan_prefix();
        }
        let mut prefix = super::view::PrefixIdentities::default();
        self.scan_display(|record| {
            prefix.visit_owned_prefix(record);
            Ok(())
        })?;
        Ok(prefix)
    }

    fn scan_from(
        &mut self,
        mut after_seq: u64,
        select: impl Fn(JournalKind) -> bool,
        mut consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        loop {
            let cursor_before_page = after_seq;
            let request = if self.display_only {
                Request::ReadDisplayRecords {
                    snapshot: self.snapshot.clone(),
                    after_seq,
                    limit: 64,
                }
            } else {
                Request::ReadRecords {
                    snapshot: self.snapshot.clone(),
                    after_seq,
                    limit: 64,
                }
            };
            let response = self.store.request(request)?;
            let Response::Records { page } = response else {
                bail!("storage returned an unexpected record page response")
            };
            ensure!(
                page.snapshot == self.snapshot,
                "storage changed the fixed snapshot while paging"
            );
            for record in page.records {
                ensure!(
                    record.session_id == self.snapshot.session.session_id
                        && record.session_seq > after_seq
                        && record.session_seq <= self.snapshot.revision.session_seq
                        && (!self.display_only || record.entry.kind().is_display_record()),
                    "storage record escaped the requested snapshot"
                );
                after_seq = record.session_seq;
                if select(record.entry.kind()) {
                    consume(record)?;
                }
            }
            match page.next_after_seq {
                Some(next) => {
                    ensure!(
                        next == after_seq
                            && after_seq > cursor_before_page
                            && after_seq < self.snapshot.revision.session_seq,
                        "storage record page made no progress"
                    );
                }
                None => {
                    ensure!(
                        self.display_only || after_seq == self.snapshot.revision.session_seq,
                        "storage returned an incomplete snapshot"
                    );
                    return Ok(());
                }
            }
        }
    }
    pub(crate) fn scan_selected_after(
        &mut self,
        previous: &RemoteJournalCursor,
        select: fn(JournalKind) -> bool,
        consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<bool> {
        if previous.snapshot.session != self.snapshot.session
            || previous.snapshot.revision.session_seq > self.snapshot.revision.session_seq
        {
            return Ok(false);
        }
        // Verify the immutable old prefix by a bounded pass before presenting a
        // suffix as append-only. The provider may reject an expired old handle.
        let old = match self.store.request(Request::CompareSnapshots {
            snapshot: self.snapshot.clone(),
            prefix: previous.snapshot.clone(),
        }) {
            Ok(Response::SnapshotPrefix { matches }) => matches,
            _ => false,
        };
        if !old {
            return Ok(false);
        }
        self.scan_from(previous.snapshot.revision.session_seq, select, consume)?;
        Ok(true)
    }
}
impl Drop for RemoteJournalSnapshot {
    fn drop(&mut self) {
        let _ = self.store.request(Request::ReleaseSnapshot {
            snapshot: self.snapshot.clone(),
        });
    }
}

pub(crate) struct RemoteValidatedRead {
    source: RemoteJournalSnapshot,
    resume: StorageResumeState,
    prefix_history_fingerprints: Option<Vec<[u8; 32]>>,
}

enum DisplayPurpose {
    Render,
    LatestCandidate,
}

impl RemoteValidatedRead {
    pub(crate) fn open(store: RemoteSessionStore) -> Result<Self> {
        Self::validate(store, None, None).map(|(read, _)| read)
    }
    pub(crate) fn open_for_display(store: RemoteSessionStore) -> Result<Self> {
        Self::display_read(store, DisplayPurpose::Render)
    }

    pub(super) fn open_for_latest_candidate(store: RemoteSessionStore) -> Result<Option<Self>> {
        let read = Self::display_read(store, DisplayPurpose::LatestCandidate)?;
        Ok((!read.history().is_empty()).then_some(read))
    }

    fn display_read(store: RemoteSessionStore, purpose: DisplayPurpose) -> Result<Self> {
        if let Some(read) = Self::projected_display(&store, purpose)? {
            return Ok(read);
        }
        Self::open_display_records(store)
    }

    pub(crate) fn open_display_records(store: RemoteSessionStore) -> Result<Self> {
        Self::validate(store, None, DisplayRecordWriter::new_for_replay()).map(|(read, _)| read)
    }

    pub(super) fn open_projected_display(store: &RemoteSessionStore) -> Result<Option<Self>> {
        Self::projected_display(store, DisplayPurpose::Render)
    }

    fn projected_display(
        store: &RemoteSessionStore,
        purpose: DisplayPurpose,
    ) -> Result<Option<Self>> {
        if !store.service.supports_display_projection() {
            return Ok(None);
        }
        #[cfg(feature = "memory-diagnostics")]
        let trace = crate::memory_diagnostics::Scope::new("storage.display.projected_open");
        let request = Request::OpenDisplaySnapshot {
            session: store.descriptor.session.clone(),
        };
        let response = store.request(request)?;
        let Response::DisplaySnapshot { projection } = response else {
            bail!("storage returned an unexpected display snapshot response");
        };
        let Some(projection) = projection else {
            return Ok(None);
        };
        #[cfg(feature = "memory-diagnostics")]
        trace.sample(
            "storage.display.validated_response",
            &[(
                "canonical_rows",
                projection.state.conversation.messages.len(),
            )],
        );
        let mut source = RemoteJournalSnapshot {
            store: store.clone(),
            snapshot: projection.snapshot,
            display_records: None,
            display_only: true,
        };
        // Only auto-selection discards an empty, validated conversation.
        // An explicitly opened chat may still have displayable events.
        let discard = matches!(purpose, DisplayPurpose::LatestCandidate)
            && projection.state.conversation.messages.is_empty();
        if !discard && let Some(mut display) = DisplayRecordWriter::new_for_replay() {
            #[cfg(feature = "memory-diagnostics")]
            let mut first_record = true;
            source.scan_display(|record| {
                #[cfg(feature = "memory-diagnostics")]
                if std::mem::take(&mut first_record) {
                    trace.sample("storage.display.first_record_live", &[]);
                }
                display.push(&record);
                Ok(())
            })?;
            source.display_records = display.finish();
            #[cfg(feature = "memory-diagnostics")]
            trace.sample(
                "storage.display.records_scanned",
                &[("stage_ready", usize::from(source.display_records.is_some()))],
            );
        }
        Ok(Some(Self {
            source,
            resume: projection.state,
            prefix_history_fingerprints: None,
        }))
    }

    pub(crate) fn open_for_display_if_changed(
        store: RemoteSessionStore,
        cached_source: &super::view::RemoteCacheSource,
    ) -> Result<Option<Self>> {
        let source = store.snapshot()?;
        if cached_source.matches_snapshot_source(source.descriptor()) {
            return Ok(None);
        }
        if let Some(read) = Self::open_projected_display(&store)? {
            return Ok(Some(read));
        }
        Self::validate_snapshot(store, source, None, DisplayRecordWriter::new_for_replay())
            .map(|(read, _)| Some(read))
    }

    pub(crate) fn open_with_cursor(
        store: RemoteSessionStore,
        previous: Option<&RemoteJournalCursor>,
    ) -> Result<(Self, bool)> {
        Self::validate(store, previous, DisplayRecordWriter::new())
    }
    fn validate(
        store: RemoteSessionStore,
        previous: Option<&RemoteJournalCursor>,
        display: Option<DisplayRecordWriter>,
    ) -> Result<(Self, bool)> {
        let source = store.snapshot()?;
        Self::validate_snapshot(store, source, previous, display)
    }

    fn validate_snapshot(
        store: RemoteSessionStore,
        mut source: RemoteJournalSnapshot,
        previous: Option<&RemoteJournalCursor>,
        mut display: Option<DisplayRecordWriter>,
    ) -> Result<(Self, bool)> {
        #[cfg(feature = "memory-diagnostics")]
        let trace = crate::memory_diagnostics::Scope::new("storage.snapshot.validate_records");
        let prefix_matches = match previous {
            Some(previous) => matches!(
                store.request(Request::CompareSnapshots {
                    snapshot: source.snapshot.clone(),
                    prefix: previous.snapshot.clone()
                }),
                Ok(Response::SnapshotPrefix { matches: true })
            ),
            None => false,
        };
        let prefix_seq = previous
            .filter(|_| prefix_matches)
            .map(|previous| previous.last_session_seq());
        let mut prefix_history_fingerprints = prefix_seq.filter(|seq| *seq == 0).map(|_| vec![]);
        let mut validation = proteus_session_semantics::JournalValidationState::default();
        let pages = crate::model_standard::HistoryPages::default();
        let mut cooled_at = 0;
        let mut usage = proteus_session_semantics::UsageProjection::default();
        let mut context = proteus_session_semantics::ModelContextProjection::current_only();
        let mut next_seq = 1;
        #[cfg(feature = "memory-diagnostics")]
        let mut first_record = true;
        source.scan(|record| {
            #[cfg(feature = "memory-diagnostics")]
            if std::mem::take(&mut first_record) {
                trace.sample("storage.snapshot.first_record_live", &[]);
            }
            let record_seq = record.session_seq;
            validation.apply_sequenced_for_read(
                store.session_id(),
                record,
                &mut next_seq,
                |record| {
                    usage.apply(record);
                    context.apply(record);
                    if let Some(display) = &mut display
                        && is_display_kind(record.entry.kind())
                    {
                        display.push(record);
                    }
                },
            )?;
            // A large display bypasses the worker's single-response projection.
            // Bound the validated copy during replay as well as during Resume.
            // Use the actual staged byte count so tiny appends don't rescan the
            // growing prefix at every journal record.
            if let Some(stage) = &display
                && stage.written_bytes() - cooled_at >= 4 * 1024 * 1024
            {
                cooled_at = stage.written_bytes();
                let _ = validation.evict_history(&pages);
            }
            if prefix_seq == Some(record_seq) {
                prefix_history_fingerprints = Some(
                    validation
                        .history()
                        .iter()
                        .map(proteus_session_semantics::history_message_sha256)
                        .collect::<Result<_>>()?,
                );
            }
            Ok(())
        })?;
        source.display_records = display.and_then(DisplayRecordWriter::finish);
        #[cfg(feature = "memory-diagnostics")]
        trace.sample("storage.snapshot.records_validated", &[]);

        ensure!(
            validation.history_revision() == source.snapshot.revision.history_revision,
            "storage snapshot history revision mismatch"
        );
        let resume = StorageResumeState {
            last_history_turn: validation.last_history_turn(),
            interrupted_turns: validation.interrupted_turns(),
            conversation: StorageConversation {
                revision: source.snapshot.revision,
                model_context: context.into_snapshot(),
                messages: validation.into_history(),
            },
            usage: usage.into_snapshot(store.session_id()),
        };
        Ok((
            Self {
                source,
                resume,
                prefix_history_fingerprints,
            },
            prefix_matches,
        ))
    }
    pub(crate) fn cursor(&self) -> RemoteJournalCursor {
        self.source.cursor()
    }
    pub(crate) fn history(&self) -> &[CanonicalMessage] {
        &self.resume.conversation.messages
    }
    pub(crate) fn history_revision(&self) -> u64 {
        self.resume.conversation.revision.history_revision
    }
    pub(crate) fn take_prefix_history_fingerprints(&mut self) -> Option<Vec<[u8; 32]>> {
        self.prefix_history_fingerprints.take()
    }
    pub(crate) fn into_parts(self) -> (RemoteJournalSnapshot, StorageResumeState) {
        (self.source, self.resume)
    }
    pub(crate) fn into_resume_state(self) -> StorageResumeState {
        self.resume
    }
}
