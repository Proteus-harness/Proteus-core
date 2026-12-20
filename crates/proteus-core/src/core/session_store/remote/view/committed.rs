//! Publish the display projection from records acknowledged by the writer.
use super::*;
use crate::core::history_message_sha256;
use proteus_contracts::{
    app_protocol::AppTranscriptBase,
    contracts::{StorageConversation, StorageSnapshot, StorageWriterLease},
};

use super::super::{
    Request, Response,
    snapshot::{DisplayRecordWriter, DisplayRecords, RemoteJournalCursor, is_display_kind},
};

type RenderAppend = fn(
    &mut DisplayRecords,
    &mut PrefixIdentities,
    &[[u8; 32]],
    usize,
    &[ModelRequestUsage],
) -> Result<Option<SessionTranscriptAppend>>;

pub(crate) struct CommittedDisplay {
    pub(in crate::core::session_store::remote) start: StorageSnapshot,
    pub(in crate::core::session_store::remote) end: StorageSnapshot,
    pub(in crate::core::session_store::remote) conversation: StorageConversation,
    pub(in crate::core::session_store::remote) usage: SessionUsageSnapshot,
    pub(in crate::core::session_store::remote) records: DisplayRecords,
}

pub(crate) struct SealedDisplayCapture {
    /// A hint only: storage validates the exact pinned end before any reuse.
    pub(crate) local: std::sync::Arc<Vec<crate::model_standard::CanonicalMessage>>,
    pub(in crate::core::session_store::remote) start: StorageSnapshot,
    pub(in crate::core::session_store::remote) end: StorageSnapshot,
    pub(in crate::core::session_store::remote) lease: StorageWriterLease,
    pub(in crate::core::session_store::remote) records: DisplayRecords,
}

impl RemoteJournalSnapshot {
    /// A named display may lag by more than one turn after a shutdown or
    /// overlapping refreshes. The old prefix and *all* missing records must
    /// belong to this exact snapshot. Never join a new spool to a stale head.
    pub(in crate::core::session_store::remote) fn verified_display_suffix(
        &mut self,
        base: &RemoteCacheSource,
    ) -> Option<DisplayRecords> {
        let gap = self
            .descriptor()
            .revision
            .session_seq
            .checked_sub(base.snapshot.revision.session_seq)?;
        if !(1..=4096).contains(&gap) {
            return None;
        }
        let start = RemoteJournalCursor {
            snapshot: base.snapshot.clone(),
        };
        let mut records = DisplayRecordWriter::new()?;
        if !self
            .scan_selected_after(&start, is_display_kind, |record| {
                records.push(&record);
                Ok(())
            })
            .ok()?
        {
            return None;
        }
        records.finish()
    }
}

impl RemoteSessionStore {
    /// A shutdown in the middle of a turn leaves a valid index behind the
    /// journal head. Recover only the missing records against a fixed snapshot.
    pub(crate) fn resume_appended_view(
        &self,
        base: RemoteCacheSource,
        page: SessionReadView,
        render_append: RenderAppend,
    ) -> Option<(RemoteCacheSource, SessionReadView)> {
        let previous = cache::header_for_append(self)?;
        if previous.source != base || previous.prefix.is_none() {
            return None;
        }
        let mut snapshot = self.snapshot().ok()?;
        let source = RemoteCacheSource::from_cursor(snapshot.cursor());
        let records = snapshot.verified_display_suffix(&base)?;
        let Response::Usage { usage } = self
            .request(Request::ReadUsage {
                snapshot: source.snapshot.clone(),
            })
            .ok()?
        else {
            return None;
        };
        let conversation = snapshot
            .conversation(proteus_contracts::contracts::StorageHistoryPoint::Current)
            .ok()?;
        drop(snapshot);
        let view = self.extend_display(
            previous,
            &source,
            conversation,
            usage,
            records,
            render_append,
            Some(page),
        )?;
        Some((source, view))
    }

    pub(crate) fn publish_sealed_view(
        &self,
        sealed: SealedDisplayCapture,
        render_append: RenderAppend,
    ) -> Option<SessionReadView> {
        let previous = cache::header_for_append(self)?;
        previous.prefix.as_ref()?;
        let committed = self.hydrate_display_capture(sealed, &previous.source)?;
        self.publish_committed_view(previous, committed, render_append)
    }

    pub(super) fn publish_committed_view(
        &self,
        previous: cache::Header<()>,
        committed: CommittedDisplay,
        render_append: RenderAppend,
    ) -> Option<SessionReadView> {
        let CommittedDisplay {
            start,
            end,
            conversation,
            usage,
            records,
        } = committed;
        let baseline_source = RemoteCacheSource { snapshot: start };
        let source = RemoteCacheSource { snapshot: end };
        if previous.source != baseline_source {
            return None;
        }
        self.extend_display(
            previous,
            &source,
            conversation,
            usage,
            records,
            render_append,
            None,
        )
    }

    fn extend_display(
        &self,
        previous: cache::Header<()>,
        source: &RemoteCacheSource,
        conversation: proteus_contracts::contracts::StorageConversation,
        usage: SessionUsageSnapshot,
        mut records: DisplayRecords,
        render_append: RenderAppend,
        fallback: Option<SessionReadView>,
    ) -> Option<SessionReadView> {
        if source.snapshot.revision != conversation.revision
            || usage.session_id != self.session_id()
        {
            return None;
        }
        let mut prefix = cache::read_prefix(self, previous.prefix.as_deref()?)?;
        let count = previous.conversation.rows;
        let history = &conversation.messages;
        let baseline = std::mem::take(&mut prefix.history);
        // Independent display appends always preserve the canonical prefix; a
        // compaction, reset or different content requires a complete projection.
        if baseline.len() != count
            || history
                .get(..count)?
                .iter()
                .zip(&baseline)
                .any(|(message, expected)| {
                    history_message_sha256(message).ok().as_ref() != Some(expected)
                })
        {
            return None;
        }
        let added = render_append(
            &mut records,
            &mut prefix,
            &baseline,
            history.len(),
            &usage.requests,
        )
        .ok()??;
        // The staged journal file is no longer an input to cache publication.
        drop(records);
        if history.len().checked_sub(count)? != added.conversation_appended {
            return None;
        }
        prefix.history = baseline;
        for message in &history[count..] {
            prefix.history.push(history_message_sha256(message).ok()?);
        }
        let mut next = previous.with_usage(usage);
        let base = AppTranscriptBase {
            revision: next.source.revision()?,
            common_prefix: next.transcript.rows,
        };
        next.source = source.clone();
        next.summary = cache::summary(self, history).ok()?;
        next.revision = conversation.revision.history_revision;
        next.context_summary = crate::core::summarize_context_history(history);
        let publish = || {
            next.conversation = cache::extend_known_section(
                self,
                source,
                next.conversation,
                &conversation.messages,
            )?;
            // Only the saved sections are needed after these last uses. Do not
            // keep the decoded conversation or context alive during later cache I/O.
            drop(conversation.messages);
            next.transcript =
                cache::append_section(self, source, next.transcript, &added.transcript)?;
            next.context = cache::write_section(self, source, &conversation.model_context)?;
            drop(conversation.model_context);
            next.cursor = Some(super::super::snapshot::RemoteJournalCursor {
                snapshot: source.snapshot.clone(),
            });
            next.base = Some(base);
            next.prefix = cache::write_prefix(self, source, &prefix);
            drop(prefix);
            cache::update_tools(self, source, &mut next.tools, &added.transcript)?;
            cache::publish(self, &next)?;
            // Read-back validates a fresh header; do not retain both inventories.
            drop(next);
            cache::load_published_view(self, source)
        };
        publish().or_else(|| {
            // A live send can advance the head before cache publication. The
            // verified suffix is still contiguous with the old named page.
            let mut view = fallback?;
            view.summary.message_count = count + added.conversation_appended;
            view.revision = source.snapshot.revision.history_revision;
            view.transcript.extend(added.transcript);
            Some(view)
        })
    }
}
