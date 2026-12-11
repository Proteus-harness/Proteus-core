//! Refresh display after a turn when committed rows could not update the cache.
use super::*;
use crate::core::session_store::remote::snapshot::RemoteJournalCursor;
use proteus_contracts::app_protocol::AppTranscriptBase;

impl RemoteSessionStore {
    pub(crate) fn project_read_view(
        &self,
        mut full_renderer: impl FnMut(&mut RemoteJournalSnapshot) -> Result<Vec<AppTranscriptMessage>>,
        mut append_renderer: impl FnMut(
            &mut RemoteJournalSnapshot,
            &RemoteJournalCursor,
            &[[u8; 32]],
            usize,
        ) -> Result<Option<SessionTranscriptAppend>>,
    ) -> Result<SessionReadView> {
        if let Some(read) = RemoteValidatedRead::open_projected_display(self)? {
            return self.project_validated_view(read, cfg!(unix), full_renderer);
        }

        // Older workers and oversized projections need the canonical reader.
        // Reuse its certified suffix if it can extend the previous view.
        let previous = cache::header_for_append(self).filter(|header| header.cursor.is_some());
        let (mut read, prefix_matches) = RemoteValidatedRead::open_with_cursor(
            self.clone(),
            previous.as_ref().and_then(|header| header.cursor.as_ref()),
        )?;
        let cursor = read.cursor();
        let source = RemoteCacheSource::from_cursor(cursor.clone());
        let baseline = read.take_prefix_history_fingerprints();
        let (mut snapshot, state) = read.into_parts();
        if let (true, Some(previous), Some(baseline)) = (prefix_matches, previous, baseline)
            && baseline.len() == previous.conversation.rows
            && let Some(suffix) = append_renderer(
                &mut snapshot,
                previous.cursor.as_ref().expect("filtered cursor"),
                &baseline,
                state.conversation.messages.len(),
            )?
            && state
                .conversation
                .messages
                .len()
                .checked_sub(previous.conversation.rows)
                == Some(suffix.conversation_appended)
        {
            #[cfg(feature = "memory-diagnostics")]
            let transcript_appended = suffix.transcript.len();
            let publish = || {
                // This decoded header is local to publication; fallback reloads
                // the current HEAD instead of reusing the previous value.
                // The full fallback still owns this report if publication
                // or read-back fails. The header only reads it.
                let mut next = previous.with_usage(&state.usage);
                let previous_source = std::mem::replace(&mut next.source, source.clone());
                let common_prefix = next.transcript.rows;
                next.summary = cache::summary(self, &state.conversation.messages).ok()?;
                next.prefix = display_prefix(&mut snapshot, &state.conversation.messages, baseline)
                    .ok()
                    .and_then(|index| cache::write_prefix(self, &source, &index));
                next.revision = state.conversation.revision.history_revision;
                next.context_summary =
                    crate::core::summarize_context_history(&state.conversation.messages);
                next.conversation = cache::extend_known_section(
                    self,
                    &source,
                    next.conversation,
                    &state.conversation.messages,
                )?;
                next.transcript =
                    cache::append_section(self, &source, next.transcript, &suffix.transcript)?;
                next.context =
                    cache::write_section(self, &source, &state.conversation.model_context)?;
                next.cursor = Some(cursor.clone());
                next.base = Some(AppTranscriptBase {
                    revision: previous_source.revision()?,
                    common_prefix,
                });
                cache::update_tools(self, &source, &mut next.tools, &suffix.transcript)?;
                // A failed publish or read-back renders the validated snapshot,
                // not this suffix. Keep neither the rows nor two page indexes.
                drop(suffix.transcript);
                cache::publish(self, &next)?;
                drop(next);
                cache::load_published_view(self, &source)
            };
            if let Some(view) = publish() {
                #[cfg(feature = "memory-diagnostics")]
                crate::memory_diagnostics::point(
                    "read_view.incremental.append_saved",
                    &[
                        ("conversation_appended", suffix.conversation_appended),
                        ("transcript_appended", transcript_appended),
                    ],
                );
                return Ok(view);
            }
        }
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("read_view.incremental.full_fallback", &[]);
        let transcript = full_renderer(&mut snapshot)?;
        let prefix = display_prefix(&mut snapshot, &state.conversation.messages, Vec::new())?;
        let model = SessionReadModel {
            summary: cache::summary(self, &state.conversation.messages)?,
            conversation: ConversationSnapshot {
                revision: state.conversation.revision.history_revision,
                messages: state.conversation.messages,
                model_context: state.conversation.model_context,
            },
            transcript,
            usage: state.usage,
            prefix: Some(prefix),
        };
        let saved = cache::save_model(self, &source, &model, Some(&cursor)).is_some();
        let fallback = model.into_unpaged_view();
        if saved && let Some(view) = cache::load_published_view(self, &source) {
            return Ok(view);
        }
        Ok(fallback)
    }
}

impl SessionReadModel {
    /// Keep the validated fallback, not its canonical history and cache indexes,
    /// while reading the freshly published tail from storage.
    fn into_unpaged_view(self) -> SessionReadView {
        SessionReadView {
            summary: self.summary,
            revision: self.conversation.revision,
            transcript: self.transcript,
            cursor: None,
        }
    }
}
