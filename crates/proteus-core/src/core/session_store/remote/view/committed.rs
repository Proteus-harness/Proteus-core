//! Publish the display projection from records acknowledged by the writer.
use super::*;
use crate::core::history_message_sha256;
use proteus_contracts::{
    app_protocol::AppTranscriptBase,
    contracts::{StorageResumeState, StorageSnapshot},
};

use super::super::snapshot::DisplayRecords;

pub(crate) struct CommittedDisplay {
    pub(in crate::core::session_store::remote) start: StorageSnapshot,
    pub(in crate::core::session_store::remote) end: StorageSnapshot,
    pub(in crate::core::session_store::remote) state: StorageResumeState,
    pub(in crate::core::session_store::remote) records: DisplayRecords,
}

impl RemoteSessionStore {
    pub(crate) fn publish_committed_view(
        &self,
        committed: CommittedDisplay,
        render_append: impl FnOnce(
            &mut DisplayRecords,
            &mut PrefixIdentities,
            &[[u8; 32]],
            usize,
            &[ModelRequestUsage],
        ) -> Result<Option<SessionTranscriptAppend>>,
    ) -> Option<SessionReadView> {
        let CommittedDisplay {
            start,
            end,
            state,
            mut records,
        } = committed;
        let previous = cache::header_for_append(self)?;
        let baseline_source = RemoteCacheSource { snapshot: start };
        let source = RemoteCacheSource { snapshot: end };
        if previous.source != baseline_source
            || source.snapshot.revision != state.conversation.revision
        {
            return None;
        }
        let mut prefix = cache::read_prefix(self, previous.prefix.as_deref()?)?;
        let count = previous.conversation.rows;
        let history = &state.conversation.messages;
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
            &state.usage.requests,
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
        let mut next = previous.with_usage(state.usage);
        let base = AppTranscriptBase {
            revision: next.source.revision()?,
            common_prefix: next.transcript.rows,
        };
        next.source = source.clone();
        next.summary = cache::summary(self, history).ok()?;
        next.revision = state.conversation.revision.history_revision;
        next.context_summary = crate::core::summarize_context_history(history);
        next.conversation = cache::extend_known_section(self, &source, next.conversation, history)?;
        // Only the saved sections are needed after these last uses. Do not
        // keep the decoded conversation or context alive during later cache I/O.
        drop(state.conversation.messages);
        next.transcript = cache::append_section(self, &source, next.transcript, &added.transcript)?;
        next.context = cache::write_section(self, &source, &state.conversation.model_context)?;
        drop(state.conversation.model_context);
        next.cursor = Some(super::super::snapshot::RemoteJournalCursor {
            snapshot: source.snapshot.clone(),
        });
        next.base = Some(base);
        next.prefix = cache::write_prefix(self, &source, &prefix);
        drop(prefix);
        cache::update_tools(self, &source, &mut next.tools, &added.transcript)?;
        drop(added);
        cache::publish(self, &next)?;
        // Read-back validates a fresh header; do not retain both inventories.
        drop(next);
        cache::load_published_view(self, &source)
    }
}
