use std::{borrow::Cow, collections::HashSet, sync::Arc};

mod compacted_user;

use anyhow::{Result, ensure};
use proteus_session_semantics::journal::redaction::redacted_history_row;

use crate::{
    contracts::WorkflowHistoryUpdate,
    domain::{HistoryCompactionReport, MessageId, TurnId},
    model_standard::{CanonicalMessage, MessageRole},
};

#[derive(Debug)]
pub(super) struct PreparedHistoryUpdate<'a> {
    pub(super) final_messages: Vec<CanonicalMessage>,
    // For terminal appends, final_messages holds only the new rows until
    // storage reconciliation establishes which prefix was actually kept.
    opening: Option<Arc<Vec<CanonicalMessage>>>,
    pub(super) changed_count: usize,
    latest_change: Option<(usize, &'a HistoryCompactionReport)>,
}

impl<'a> PreparedHistoryUpdate<'a> {
    // Checkpoints count all reports, but the journal counts only actual changes.
    pub(super) fn latest_since(&self, reported: usize) -> Option<&'a HistoryCompactionReport> {
        self.latest_change
            .filter(|(index, _)| *index >= reported)
            .map(|(_, report)| report)
    }
}

#[cfg(test)]
fn prepare_history_update<'a>(
    current_history: &[CanonicalMessage],
    persisted_user_message: &CanonicalMessage,
    new_messages: &[CanonicalMessage],
    history_replacement: Option<&[CanonicalMessage]>,
    compactions: &'a [HistoryCompactionReport],
    runtime_user_messages: &HashSet<MessageId>,
) -> Result<PreparedHistoryUpdate<'a>> {
    prepare_owned_history_update(
        Arc::new(current_history.to_vec()),
        persisted_user_message,
        new_messages.to_vec(),
        history_replacement.map(<[_]>::to_vec),
        compactions,
        runtime_user_messages,
    )
}

pub(super) fn prepare_owned_history_update<'a>(
    current_history: Arc<Vec<CanonicalMessage>>,
    persisted_user_message: &CanonicalMessage,
    new_messages: Vec<CanonicalMessage>,
    history_replacement: Option<Vec<CanonicalMessage>>,
    compactions: &'a [HistoryCompactionReport],
    runtime_user_messages: &HashSet<MessageId>,
) -> Result<PreparedHistoryUpdate<'a>> {
    ensure!(
        !new_messages.is_empty(),
        "workflow returned no new persistent turn messages"
    );
    // A checkpoint may already have installed a new live history. Reuse the
    // opening buffer in that case. Otherwise borrow it until validation has
    // selected a prefix, so replacement never copies the discarded messages.
    let shared;
    let prefix = match Arc::try_unwrap(current_history) {
        Ok(rows) => Cow::Owned(rows),
        Err(rows) => {
            shared = rows;
            Cow::Borrowed(shared.as_slice())
        }
    };
    prepare_update(
        prefix,
        persisted_user_message,
        Cow::Owned(new_messages),
        history_replacement.map(Cow::Owned),
        compactions,
        runtime_user_messages,
    )
}

pub(super) fn prepare_terminal_history_update<'a>(
    opening: Arc<Vec<CanonicalMessage>>,
    persisted_user_message: &CanonicalMessage,
    new_messages: Vec<CanonicalMessage>,
    history_replacement: Option<Vec<CanonicalMessage>>,
    compactions: &'a [HistoryCompactionReport],
    runtime_user_messages: &HashSet<MessageId>,
) -> Result<PreparedHistoryUpdate<'a>> {
    if history_replacement.is_some() || compactions.iter().any(|report| report.changed) {
        return prepare_owned_history_update(
            opening,
            persisted_user_message,
            new_messages,
            history_replacement,
            compactions,
            runtime_user_messages,
        );
    }
    ensure!(
        !new_messages.is_empty(),
        "workflow returned no new persistent turn messages"
    );
    validate_update_rows(
        &opening,
        persisted_user_message,
        &new_messages,
        None,
        runtime_user_messages,
    )?;
    Ok(PreparedHistoryUpdate {
        final_messages: new_messages,
        opening: Some(opening),
        changed_count: 0,
        latest_change: None,
    })
}

/// A checkpoint or failed workflow may contain a replacement without a later answer.
pub(super) fn prepare_progress<'a>(
    current_history: &[CanonicalMessage],
    persisted_user_message: &CanonicalMessage,
    progress: &'a WorkflowHistoryUpdate,
    runtime_user_messages: &HashSet<MessageId>,
) -> Result<PreparedHistoryUpdate<'a>> {
    ensure!(
        !progress.new_messages.is_empty() || progress.history_replacement.is_some(),
        "workflow failure returned an empty history update"
    );
    prepare_update(
        Cow::Borrowed(current_history),
        persisted_user_message,
        Cow::Borrowed(&progress.new_messages),
        progress.history_replacement.as_deref().map(Cow::Borrowed),
        &progress.compactions,
        runtime_user_messages,
    )
}

fn extend_history_messages(
    history: &mut Vec<CanonicalMessage>,
    messages: Cow<'_, [CanonicalMessage]>,
) {
    match messages {
        Cow::Borrowed(rows) => history.extend_from_slice(rows),
        Cow::Owned(rows) => history.extend(rows),
    }
}

fn prepare_update<'a>(
    current_history: Cow<'_, [CanonicalMessage]>,
    persisted_user_message: &CanonicalMessage,
    new_messages: Cow<'_, [CanonicalMessage]>,
    history_replacement: Option<Cow<'_, [CanonicalMessage]>>,
    compactions: &'a [HistoryCompactionReport],
    runtime_user_messages: &HashSet<MessageId>,
) -> Result<PreparedHistoryUpdate<'a>> {
    validate_update_rows(
        current_history.as_ref(),
        persisted_user_message,
        new_messages.as_ref(),
        history_replacement.as_deref(),
        runtime_user_messages,
    )?;

    let mut changes = compactions
        .iter()
        .enumerate()
        .filter(|(_, report)| report.changed);
    let latest_change = changes.next_back();
    let replace = latest_change.is_some();
    let prefix = match (replace, history_replacement) {
        (true, None) => {
            anyhow::bail!("workflow reported changed compaction without history replacement")
        }
        (false, Some(_)) => {
            anyhow::bail!("workflow returned history replacement without changed compaction")
        }
        (true, Some(replacement)) => {
            compacted_user::validate_current_user(
                current_history.as_ref(),
                persisted_user_message,
                replacement.as_ref(),
                compactions,
            )?;
            replacement
        }
        (false, None) => current_history,
    };
    let mut final_messages = match prefix {
        Cow::Borrowed(rows) => {
            let mut messages = Vec::with_capacity(rows.len() + new_messages.len());
            messages.extend_from_slice(rows);
            messages
        }
        Cow::Owned(mut rows) => {
            if replace {
                // A compacted prefix may still own room for the old, larger history.
                rows.shrink_to(rows.len() + new_messages.len());
            }
            rows.reserve_exact(new_messages.len());
            rows
        }
    };
    extend_history_messages(&mut final_messages, new_messages);
    Ok(PreparedHistoryUpdate {
        final_messages,
        opening: None,
        changed_count: usize::from(replace) + changes.count(),
        latest_change,
    })
}

fn validate_update_rows(
    current_history: &[CanonicalMessage],
    persisted_user_message: &CanonicalMessage,
    new_messages: &[CanonicalMessage],
    history_replacement: Option<&[CanonicalMessage]>,
    runtime_user_messages: &HashSet<MessageId>,
) -> Result<()> {
    ensure!(
        current_history.last() == Some(persisted_user_message),
        "runtime history does not end with the persisted current user message"
    );
    ensure!(
        !new_messages
            .iter()
            .chain(history_replacement.into_iter().flatten())
            .any(|row| row.metadata.is_history_ref()),
        "an invocation history reference is not persistent content"
    );
    for (index, message) in new_messages.iter().enumerate() {
        ensure!(
            matches!(message.role, MessageRole::Assistant | MessageRole::Tool)
                || (message.role == MessageRole::User
                    && runtime_user_messages.contains(&message.id)),
            "workflow new_messages[{index}] has non-persistent turn role {:?}",
            message.role
        );
    }

    Ok(())
}

// Return just the still-uncommitted suffix. A complete or incompatible
// proposal takes the original full reconciliation and error path.
fn terminal_suffix_offset(
    current: &[CanonicalMessage],
    opening: &[CanonicalMessage],
    new_messages: &[CanonicalMessage],
) -> Option<usize> {
    let (prefix, committed) = current.split_at_checked(opening.len())?;
    (committed.len() < new_messages.len()
        && prefix == opening
        && new_messages.starts_with(committed))
    .then_some(committed.len())
}

fn complete_terminal_rows(
    opening: Arc<Vec<CanonicalMessage>>,
    mut appended: Vec<CanonicalMessage>,
) -> Vec<CanonicalMessage> {
    let mut rows = match Arc::try_unwrap(opening) {
        Ok(mut rows) => {
            rows.reserve_exact(appended.len());
            rows
        }
        Err(opening) => {
            let mut rows = Vec::with_capacity(opening.len() + appended.len());
            rows.extend_from_slice(&opening);
            rows
        }
    };
    rows.append(&mut appended);
    rows
}

impl super::AgentRuntime {
    pub(super) async fn commit_history_update(
        &self,
        turn_id: TurnId,
        mut update: PreparedHistoryUpdate<'_>,
        preserve_completed_suffix: bool,
    ) -> Result<()> {
        let mut history = self.session.history.lock().await;
        let mut pending_compaction = update.latest_since(0);
        let had_compactions = pending_compaction.is_some();
        if let Some(store) = &self.session.session_store {
            // A callback can lose its acknowledgement after its journal append.
            let (committed_history, recorded_compactions) = store
                .committed_history_with_local(self.session.thread_id, turn_id, history.clone())
                .await?;
            if recorded_compactions > update.changed_count {
                // The journal has superseded this whole proposal.
                drop(update);
                refresh_committed_history(&mut history, committed_history)?;
                ensure!(
                    preserve_completed_suffix,
                    "successful workflow discarded a committed preparation checkpoint"
                );
                return Ok(());
            }
            if recorded_compactions == update.changed_count {
                pending_compaction = None;
            }
            refresh_committed_history(&mut history, committed_history)?;
        }
        let mut opening = update.opening.take();
        let append_from = opening
            .as_ref()
            .and_then(|opening| terminal_suffix_offset(&history, opening, &update.final_messages));
        if append_from.is_none()
            && let Some(opening) = opening.take()
        {
            update.final_messages = complete_terminal_rows(opening, update.final_messages);
        }
        if append_from.is_none() && history.starts_with(&update.final_messages) {
            ensure!(
                preserve_completed_suffix || history.len() == update.final_messages.len(),
                "successful workflow omitted committed checkpoint progress"
            );
            // The live history already contains this prefix. Keep only its owner
            // during the optional store write and compaction bookkeeping.
            drop(update);
            if let Some(store) = &self.session.session_store
                && pending_compaction.is_some()
            {
                store
                    .replace_history(
                        self.session.thread_id,
                        Some(turn_id),
                        &history,
                        pending_compaction.cloned(),
                    )
                    .await?;
                self.session
                    .model_context
                    .lock()
                    .await
                    .compacted_to(&history);
            }
            if had_compactions {
                self.session.interrupted_turns.lock().await.clear();
            }
            return Ok(());
        }
        // An equal-length prefix was already compared above.
        let suffix = if let Some(start) = append_from {
            Some(&update.final_messages[start..])
        } else if history.len() < update.final_messages.len() {
            update.final_messages.strip_prefix(history.as_slice())
        } else {
            None
        };
        ensure!(
            suffix.is_some() || had_compactions,
            "workflow terminal history disagrees with committed checkpoints"
        );
        let replace_history = suffix.is_none() || pending_compaction.is_some();
        if let Some(store) = &self.session.session_store {
            match (suffix, pending_compaction) {
                (Some(suffix), None) => {
                    store
                        .append_history(self.session.thread_id, Some(turn_id), suffix)
                        .await?;
                }
                (_, pending_compaction) => {
                    store
                        .replace_history(
                            self.session.thread_id,
                            Some(turn_id),
                            &update.final_messages,
                            pending_compaction.cloned(),
                        )
                        .await?;
                }
            }
        }
        if replace_history {
            self.session
                .model_context
                .lock()
                .await
                .compacted_to(&update.final_messages);
        }
        if had_compactions {
            self.session.interrupted_turns.lock().await.clear();
        }
        // Falling through the initial prefix check proved this history changed.
        self.session
            .history_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if replace_history {
            self.session.pages.rotate();
        }
        if let Some(opening) = opening {
            // A checkpoint suffix can compare equal yet serialize differently.
            // Reuse the live buffer only when it is the original allocation.
            let opening = if Arc::ptr_eq(&history, &opening) {
                drop(opening);
                if let Some(rows) = Arc::get_mut(&mut history) {
                    rows.reserve_exact(update.final_messages.len());
                    rows.append(&mut update.final_messages);
                    self.session.pages.cool(rows);
                    return Ok(());
                }
                Arc::clone(&history)
            } else {
                opening
            };
            update.final_messages = complete_terminal_rows(opening, update.final_messages);
        }
        self.session.pages.cool(&mut update.final_messages);
        *history = Arc::new(update.final_messages);
        Ok(())
    }
}

impl super::SessionState {
    pub(super) async fn refresh_failed_turn(&self, turn_id: TurnId) -> Result<()> {
        let Some(store) = &self.session_store else {
            return Ok(());
        };
        let local = self.history.lock().await.clone();
        let (committed, _) = store
            .committed_history_with_local(self.thread_id, turn_id, local)
            .await?;
        let mut history = self.history.lock().await;
        refresh_committed_history(&mut history, committed)
    }
}

// A dense refresh keeps one move target per matching stored row. Its
// live index is local to a small batch, so it and the "do not reuse" bit
// both fit below the durable row index in a single machine word.
#[derive(Clone, Copy)]
struct CheckpointTarget(usize);

impl CheckpointTarget {
    const BATCH: usize = 16;
    const STRIDE: usize = 2 * Self::BATCH;

    fn new(offset: usize, row: usize) -> Self {
        debug_assert!(offset < Self::BATCH);
        Self(row * Self::STRIDE + offset)
    }

    fn offset(self) -> usize {
        self.0 % Self::BATCH
    }

    fn row(self) -> usize {
        self.0 / Self::STRIDE
    }

    fn reject(&mut self) {
        self.0 |= Self::BATCH;
    }

    fn reusable(self) -> bool {
        self.0 & Self::BATCH == 0
    }
}

const _: () = {
    assert!(CheckpointTarget::BATCH.is_power_of_two());
    // A real row indexes an allocated Vec<CanonicalMessage>. Its byte
    // length bounds the encoded target, including the entire low field.
    assert!(size_of::<CanonicalMessage>() >= CheckpointTarget::STRIDE);
};

/// Reload missing committed progress without replacing still-live values with
/// their redacted disk representation. Changed checkpoint snapshots still win.
pub(super) fn refresh_committed_history(
    history: &mut Arc<Vec<CanonicalMessage>>,
    mut durable: Vec<CanonicalMessage>,
) -> Result<()> {
    const BATCH: usize = CheckpointTarget::BATCH;
    let count = history.len();
    if count != 0
        && let Some((prefix, added)) = durable.split_at_checked(count)
        && history
            .iter()
            .zip(prefix)
            .all(|(raw, row)| raw.id == row.id)
    {
        // The immutable rows outlive the check. Keep exact ID equality
        // without copying a UUID into every temporary bucket.
        let ids: HashSet<_> = history.iter().map(|row| &row.id).collect();
        if ids.len() == count && added.iter().all(|row| !ids.contains(&row.id)) {
            drop(ids);
            // With unique aligned IDs, only differing rows need replacement.
            // Record their positions first: an error must not partially update live history.
            let mut changed = Vec::new();
            for (index, (live, stored)) in history.iter().zip(prefix).enumerate() {
                if redacted_history_row(live)?.as_ref() != stored {
                    changed.push(index);
                }
            }
            if changed.is_empty() && durable.len() == count {
                return Ok(());
            }
            if let Some(live) = Arc::get_mut(history) {
                for index in changed {
                    std::mem::swap(&mut live[index], &mut durable[index]);
                }
                // Reuse the response before growing a tight local buffer, but
                // do not inherit a reserve larger than the old prefix.
                if durable.len() > live.capacity() && durable.capacity() - count < count {
                    durable[..count].swap_with_slice(live);
                    *live = durable;
                } else {
                    live.extend(durable.into_iter().skip(count));
                }
            } else {
                // A reader still owns the old history. Use the already
                // decoded response, copying only the live envelopes we retain.
                let mut changed = changed.into_iter().peekable();
                for (index, (saved, live)) in durable.iter_mut().zip(history.iter()).enumerate() {
                    if changed.next_if_eq(&index).is_none() {
                        saved.clone_from(live);
                    }
                }
                *history = Arc::new(durable);
            }
            return Ok(());
        }
    }
    // Keep the last live index per ID even when rows are reordered or repeated.
    let mut originals = std::collections::HashMap::new();
    if durable.len() <= count / 2 {
        // Compaction can discard almost the entire history. Index only IDs
        // still needed, using the end of the live slice for unmatched rows.
        originals.reserve(durable.len());
        originals.extend(durable.iter().map(|row| (&row.id, count)));
        for (index, row) in history.iter().enumerate() {
            if let Some(source) = originals.get_mut(&row.id) {
                *source = index;
            }
        }
    } else {
        originals.reserve(count);
        for (index, row) in history.iter().enumerate() {
            originals.insert(&row.id, index);
        }
    }
    let source_for =
        |row: &CanonicalMessage| originals.get(&row.id).copied().filter(|&i| i < count);
    let positions = || {
        durable
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((source_for(row)?, index)))
    };
    let mut sparse = [(0, 0); BATCH];
    let mut matches = positions();
    let mut matched = 0;
    for (slot, position) in sparse.iter_mut().zip(matches.by_ref()) {
        *slot = position;
        matched += 1;
    }
    let Some(extra) = matches.next() else {
        drop(matches);
        drop(originals);
        return refresh_sparse_checkpoint(history, durable, &mut sparse[..matched]);
    };

    // For a dense replacement, assign one contiguous range per live
    // batch. Only matching IDs need target slots.
    let mut offsets = vec![0; count.div_ceil(BATCH) + 1];
    matched = 0;
    for (source, _) in sparse
        .into_iter()
        .chain(std::iter::once(extra))
        .chain(matches)
    {
        offsets[source / BATCH] += 1;
        matched += 1;
    }
    for i in 1..offsets.len() {
        offsets[i] += offsets[i - 1];
    }
    let mut targets = vec![CheckpointTarget(0); matched];
    // Fill backward from each batch end to preserve durable order within
    // the batch. The decremented offsets then point to its start.
    for (source, index) in positions().rev() {
        let offset = &mut offsets[source / BATCH];
        *offset -= 1;
        targets[*offset] = CheckpointTarget::new(source % BATCH, index);
    }
    *offsets.last_mut().expect("end offset") = matched;
    drop(originals);

    // Validate every row in order before moving any live data. Only matching
    // destinations may inherit the original instead of the stored value.
    // The same per-row projection can borrow an already journal-safe row.
    // Comparison never needs to clone that borrow into an owned message.
    let mut redacted = Vec::with_capacity(BATCH);
    for (live, range) in history.chunks(BATCH).zip(offsets.windows(2)) {
        for row in live {
            redacted.push(redacted_history_row(row)?);
        }
        for target in &mut targets[range[0]..range[1]] {
            if &durable[target.row()] != redacted[target.offset()].as_ref() {
                target.reject();
            }
        }
        redacted.clear();
    }
    drop(redacted);
    if let Some(history) = Arc::get_mut(history) {
        for (live, range) in history.chunks_mut(BATCH).zip(offsets.windows(2)) {
            let mut moved: [Option<usize>; BATCH] = [None; BATCH];
            for &target in &targets[range[0]..range[1]] {
                if !target.reusable() {
                    continue;
                }
                let (source, index) = (target.offset(), target.row());
                if let Some(first) = moved[source] {
                    durable[index] = durable[first].clone();
                } else {
                    std::mem::swap(&mut live[source], &mut durable[index]);
                    moved[source] = Some(index);
                }
            }
        }
        *history = durable;
    } else {
        for (live, range) in history.chunks(BATCH).zip(offsets.windows(2)) {
            for &target in &targets[range[0]..range[1]] {
                if target.reusable() {
                    durable[target.row()].clone_from(&live[target.offset()]);
                }
            }
        }
        *history = Arc::new(durable);
    }
    Ok(())
}

/// A compaction with a handful of surviving IDs needs no worklists indexed
/// by the old history length. Validate unmatched live rows too, without
/// retaining a batch of redacted bodies just to compare a few values.
fn refresh_sparse_checkpoint(
    history: &mut Arc<Vec<CanonicalMessage>>,
    mut durable: Vec<CanonicalMessage>,
    targets: &mut [(usize, usize)],
) -> Result<()> {
    // Duplicate destinations for the same source stay in durable order.
    targets.sort_unstable();
    let mut remaining = targets.iter_mut().peekable();
    for (position, live) in history.iter().enumerate() {
        let redacted = redacted_history_row(live)?;
        while remaining
            .peek()
            .is_some_and(|(source, _)| *source == position)
        {
            let (source, index) = remaining.next().expect("matched source at position");
            if &durable[*index] != redacted.as_ref() {
                *source = usize::MAX;
            }
        }
    }

    let matches = targets.iter().filter(|(source, _)| *source != usize::MAX);
    if let Some(history) = Arc::get_mut(history) {
        let mut first: Option<(usize, usize)> = None;
        for &(source, index) in matches {
            if let Some((previous, destination)) = first
                && previous == source
            {
                durable[index] = durable[destination].clone();
            } else {
                std::mem::swap(&mut history[source], &mut durable[index]);
                first = Some((source, index));
            }
        }
        *history = durable;
    } else {
        for &(source, index) in matches {
            durable[index].clone_from(&history[source]);
        }
        *history = Arc::new(durable);
    }
    Ok(())
}

#[cfg(test)]
mod shared_refresh_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // Keep the unique-owner tests focused on live and durable row allocations.
    fn refresh_committed_history(
        history: &mut Vec<CanonicalMessage>,
        durable: Vec<CanonicalMessage>,
    ) -> Result<()> {
        let mut owner = Arc::new(std::mem::take(history));
        let result = super::refresh_committed_history(&mut owner, durable);
        *history = Arc::try_unwrap(owner).unwrap();
        result
    }

    #[test]
    fn terminal_append_keeps_opening_rows_lazy_and_only_writes_missing_suffix() {
        let mut before: Vec<_> = (0..4_096)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "history"))
            .collect();
        before.push(CanonicalMessage::text(MessageRole::User, "prompt"));
        let before = Arc::new(before);
        let first = CanonicalMessage::text(MessageRole::Assistant, "first");
        let last = CanonicalMessage::text(MessageRole::Assistant, "last");
        let update = prepare_terminal_history_update(
            Arc::clone(&before),
            before.last().unwrap(),
            vec![first.clone(), last.clone()],
            None,
            &[],
            &HashSet::new(),
        )
        .unwrap();
        let opening = update.opening.unwrap();
        assert!(Arc::ptr_eq(&before, &opening));
        assert_eq!(update.final_messages, [first.clone(), last]);
        assert_eq!(
            terminal_suffix_offset(&before, &opening, &update.final_messages),
            Some(0)
        );
        let mut live = before.to_vec();
        live.push(first);
        assert_eq!(
            terminal_suffix_offset(&live, &opening, &update.final_messages),
            Some(1)
        );
        live[0] = CanonicalMessage::text(MessageRole::Assistant, "changed");
        assert_eq!(
            terminal_suffix_offset(&live, &opening, &update.final_messages),
            None
        );
    }

    #[test]
    fn refreshing_unchanged_durable_history_keeps_the_live_buffer() {
        let live = CanonicalMessage::text(MessageRole::Assistant, "known")
            .with_metadata(serde_json::json!({"secret": "live-only"}));
        let mut history = vec![live.clone()];
        let durable = crate::core::session_journal::redacted_history(&history).unwrap();
        assert_ne!(history, durable);
        let allocation = history.as_ptr();

        refresh_committed_history(&mut history, durable).unwrap();

        assert_eq!(history, vec![live]);
        assert_eq!(history.as_ptr(), allocation);
    }

    #[test]
    fn refreshing_a_checkpoint_keeps_live_values_and_adopts_missing_progress() {
        let mut live = CanonicalMessage::text(MessageRole::Assistant, "known");
        live.metadata = serde_json::json!({"secret": "live-only"}).into();
        let mut history = Vec::with_capacity(2);
        history.push(live.clone());
        let live_secret = history[0].metadata["secret"].as_str().unwrap().as_ptr();
        let mut durable = crate::core::session_journal::redacted_history(&history).unwrap();
        let completed = CanonicalMessage::text(MessageRole::Assistant, "acknowledgement lost")
            .with_metadata(serde_json::json!({"note": "new durable value"}));
        durable.push(completed.clone());
        let stored_note = durable[1].metadata["note"].as_str().unwrap().as_ptr();
        refresh_committed_history(&mut history, durable).unwrap();
        assert_eq!(history, vec![live, completed]);
        assert_eq!(
            history[0].metadata["secret"].as_str().unwrap().as_ptr(),
            live_secret
        );
        assert_eq!(
            history[1].metadata["note"].as_str().unwrap().as_ptr(),
            stored_note
        );

        // Same ordered IDs and count do not prove equal content.
        let mut durable = crate::core::session_journal::redacted_history(&history).unwrap();
        durable[0].metadata = serde_json::json!({"checkpoint": "changed"}).into();
        refresh_committed_history(&mut history, durable.clone()).unwrap();
        assert_eq!(history, durable);

        let mut replacement = history[0].clone();
        replacement.metadata = serde_json::json!({"checkpoint": "shorter"}).into();
        refresh_committed_history(&mut history, vec![replacement.clone()]).unwrap();
        assert_eq!(history, vec![replacement]);
    }

    #[test]
    fn growing_refresh_keeps_live_values_in_the_committed_buffer() {
        let mut history: Vec<_> = (0..17)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "live"))
            .collect();
        history[0].metadata = serde_json::json!({"secret": "live-only"}).into();
        let mut durable = crate::core::session_journal::redacted_history(&history).unwrap();
        durable[16].name = Some("changed checkpoint".into());
        durable.push(CanonicalMessage::text(MessageRole::Assistant, "new"));
        durable.shrink_to_fit();
        let rows = durable.as_ptr();
        let live = history[0].parts.as_ptr();
        let changed = durable[16].parts.as_ptr();
        let tail = durable[17].parts.as_ptr();

        refresh_committed_history(&mut history, durable).unwrap();
        assert_eq!(history.as_ptr(), rows);
        assert_eq!(history[0].parts.as_ptr(), live);
        assert_eq!(history[0].metadata["secret"], "live-only");
        assert_eq!(history[16].parts.as_ptr(), changed);
        assert_eq!(history[16].name.as_deref(), Some("changed checkpoint"));
        assert_eq!(history[17].parts.as_ptr(), tail);
    }

    #[test]
    fn aligned_refresh_keeps_unmodified_cold_bodies_and_applies_a_durable_edit() {
        use crate::{
            domain::ToolResult,
            model_standard::{ContentPart, HistoryPages},
        };
        let mut history: Vec<_> = (0..33)
            .map(|n| {
                CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult {
                        result: ToolResult::ok(format!("call-{n}"), "output ".repeat(2048))
                            .with_metadata(serde_json::json!({"aUtHoRiZaTiOn": n})),
                    }],
                )
            })
            .collect();
        // A recent body fills the ordinary hot tail, making the older rows cold.
        history.push(CanonicalMessage::text(
            MessageRole::Assistant,
            "x".repeat(2 << 20),
        ));
        HistoryPages::default().evict(&mut history).unwrap();
        history.pop();
        assert!(history.iter().all(|row| row.parts.is_cold()));
        let mut durable = crate::core::session_journal::redacted_history(&history).unwrap();
        let disk = serde_json::to_value(&durable[16]).unwrap();
        assert_eq!(
            disk["parts"][0]["payload"]["ToolResult"]["result"]["metadata"]["aUtHoRiZaTiOn"],
            "[REDACTED]"
        );
        durable[16].name = Some("durable edit".into());
        let completed = CanonicalMessage::text(MessageRole::Assistant, "checkpoint result");
        durable.push(completed.clone());

        refresh_committed_history(&mut history, durable).unwrap();

        assert_eq!(history.len(), 34);
        assert_eq!(history[16].name.as_deref(), Some("durable edit"));
        assert_eq!(history[33], completed);
        for (n, row) in history[..33].iter().enumerate().filter(|(n, _)| *n != 16) {
            assert!(row.parts.is_cold());
            row.parts.with_parts(|parts| {
                let ContentPart::ToolResult { result } = &parts[0].payload else {
                    panic!("expected tool result");
                };
                assert_eq!(result.metadata["aUtHoRiZaTiOn"], n);
            });
        }
    }

    #[test]
    fn refreshing_with_a_repeated_id_uses_the_same_last_live_row() {
        let first = CanonicalMessage::text(MessageRole::Assistant, "same text")
            .with_metadata(serde_json::json!({"secret": "first raw value"}));
        let last = first
            .clone()
            .with_metadata(serde_json::json!({"secret": "last raw value"}));
        let mut history = vec![first, last.clone()];
        let durable = crate::core::session_journal::redacted_history(&history).unwrap();
        assert_eq!(durable[0], durable[1]);
        refresh_committed_history(&mut history, durable).unwrap();
        assert_eq!(history, vec![last.clone(), last]);

        let live = history.pop().unwrap();
        let mut durable = crate::core::session_journal::redacted_history(&history).unwrap();
        durable.push(durable[0].clone());
        refresh_committed_history(&mut history, durable).unwrap();
        assert_eq!(history, vec![live.clone(), live]);
    }

    #[test]
    fn reordered_refresh_moves_the_last_match_and_keeps_changed_duplicates() {
        let first = CanonicalMessage::text(MessageRole::Assistant, "first");
        let mut last = first.clone();
        last.name = Some("last".into());
        let original = last.parts.as_ptr();
        let mut history = vec![first.clone(); 33];
        history.push(last);
        let mut durable = crate::core::session_journal::redacted_history(&history[32..]).unwrap();
        durable.swap(0, 1);
        durable.push(durable[0].clone());
        refresh_committed_history(&mut history, durable).unwrap();
        assert_eq!(history[0].parts.as_ptr(), original);
        assert_eq!(history[1], first);
        assert_eq!(history[2], history[0]);
        assert_eq!(history[0].name.as_deref(), Some("last"));
    }

    #[test]
    fn refresh_reordered_checkpoint_reuses_only_matching_live_rows() {
        let mut history: Vec<_> = (0..513)
            .map(|i| {
                CanonicalMessage::text(MessageRole::Assistant, i.to_string())
                    .with_metadata(serde_json::json!({"secret": i}))
            })
            .collect();
        let redacted = crate::core::session_journal::redacted_history(&history).unwrap();
        // Nonmonotonic destinations, crossing every batch, with two matching
        // duplicates and one checkpoint edit to the same original identity.
        let mut durable: Vec<_> = (0..513)
            .map(|i| redacted[(i * 127) % 513].clone())
            .collect();
        let alternate = durable[0].clone();
        durable[0].name = Some("checkpoint edit".into());
        durable.push(alternate.clone());
        durable.push(alternate);
        let original = history[0].clone();

        refresh_committed_history(&mut history, durable).unwrap();

        assert_eq!(history[0].name.as_deref(), Some("checkpoint edit"));
        for (i, row) in history.iter().enumerate().take(513).skip(1) {
            assert_eq!(row.metadata["secret"], (i * 127) % 513);
        }
        assert_eq!(history[513..], [original.clone(), original]);
    }

    #[test]
    fn refresh_long_replacement_keeps_one_late_matching_live_row() {
        let mut history: Vec<_> = (0..65)
            .map(|i| CanonicalMessage::text(MessageRole::Assistant, i.to_string()))
            .collect();
        history[1].metadata = serde_json::json!({"secret": "keep live"}).into();
        let mut durable: Vec<_> = (0..1_024)
            .map(|_| CanonicalMessage::text(MessageRole::System, "replacement"))
            .collect();
        durable[1_000] = crate::core::session_journal::redacted_history(&history[1..2])
            .unwrap()
            .pop()
            .unwrap();
        let original = history[1].clone();

        refresh_committed_history(&mut history, durable).unwrap();

        assert_eq!(history.len(), 1_024);
        assert_eq!(history[1_000], original);
        assert_eq!(history[1_001].role, MessageRole::System);
    }

    #[cfg(unix)]
    #[test]
    fn later_redaction_error_does_not_apply_an_earlier_replacement() {
        use crate::model_standard::ContentPart;
        use std::os::unix::ffi::OsStringExt;

        let mut history: Vec<_> = (0..40)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "live"))
            .collect();
        let mut durable = crate::core::session_journal::redacted_history(&history).unwrap();
        durable[0].name = Some("checkpoint".into());
        history.last_mut().unwrap().parts[0].payload = ContentPart::FileRef {
            path: std::ffi::OsString::from_vec(vec![0xff]).into(),
            content: None,
        };
        let original = history.clone();

        assert!(refresh_committed_history(&mut history, durable).is_err());
        assert_eq!(history, original);
    }

    #[cfg(unix)]
    #[test]
    fn shortened_checkpoint_rejects_an_invalid_unmatched_live_row() {
        use crate::model_standard::ContentPart;
        use std::os::unix::ffi::OsStringExt;

        let mut history: Vec<_> = (0..40)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "live"))
            .collect();
        let durable = crate::core::session_journal::redacted_history(&history[..1]).unwrap();
        history.last_mut().unwrap().parts[0].payload = ContentPart::FileRef {
            path: std::ffi::OsString::from_vec(vec![0xff]).into(),
            content: None,
        };
        let original = history.clone();
        let first = history[0].parts.as_ptr();

        assert!(refresh_committed_history(&mut history, durable).is_err());
        assert_eq!(history, original);
        assert_eq!(history[0].parts.as_ptr(), first);
    }

    #[test]
    fn sparse_refresh_reuses_a_live_row_across_edited_duplicates() {
        let mut history: Vec<_> = (0..129)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "old"))
            .collect();
        history[127].metadata = serde_json::json!({"secret": "reuse this"}).into();
        let retained = history[127].clone();
        let mut stored = crate::core::session_journal::redacted_history(&history[127..128])
            .unwrap()
            .pop()
            .unwrap();
        let unedited = stored.clone();
        stored.name = Some("edited checkpoint".into());
        let fresh = CanonicalMessage::text(MessageRole::System, "fresh");

        refresh_committed_history(
            &mut history,
            vec![stored.clone(), unedited.clone(), fresh.clone(), unedited],
        )
        .unwrap();

        assert_eq!(history, [stored, retained.clone(), fresh, retained]);
    }

    fn changed_report() -> HistoryCompactionReport {
        let mut report = HistoryCompactionReport::unchanged(1, None);
        report.changed = true;
        report
    }

    #[test]
    fn append_update_keeps_persisted_user_and_adds_turn_messages() {
        let user = CanonicalMessage::text(MessageRole::User, "question");
        let assistant = CanonicalMessage::text(MessageRole::Assistant, "answer");

        let update = prepare_history_update(
            std::slice::from_ref(&user),
            &user,
            std::slice::from_ref(&assistant),
            None,
            &[],
            &HashSet::new(),
        )
        .expect("append update");

        assert!(update.latest_since(0).is_none());
        assert_eq!(update.final_messages, vec![user, assistant]);
    }

    #[test]
    fn terminal_update_moves_its_workflow_messages() {
        for compacted in [false, true] {
            let user = CanonicalMessage::text(MessageRole::User, "question");
            let summary = CanonicalMessage::text(MessageRole::Assistant, "summary");
            let assistant = CanonicalMessage::text(MessageRole::Assistant, "answer");
            let answer_parts = assistant.parts.as_ptr();
            let summary_parts = summary.parts.as_ptr();
            let replacement = compacted.then(|| {
                let mut rows = Vec::with_capacity(3);
                rows.extend([user.clone(), summary]);
                rows
            });
            let replacement_rows = replacement.as_ref().map(Vec::as_ptr);
            let reports = compacted.then(changed_report);
            let update = prepare_owned_history_update(
                Arc::new(vec![user.clone()]),
                &user,
                vec![assistant],
                replacement,
                reports.as_slice(),
                &HashSet::new(),
            )
            .unwrap();

            assert_eq!(update.latest_since(0).is_some(), compacted);
            assert_eq!(update.final_messages.len(), if compacted { 3 } else { 2 });
            assert_eq!(update.final_messages[0], user);
            assert_eq!(
                update.final_messages.last().unwrap().parts.as_ptr(),
                answer_parts
            );
            if let Some(rows) = replacement_rows {
                assert_eq!(update.final_messages.as_ptr(), rows);
                assert_eq!(update.final_messages[1].parts.as_ptr(), summary_parts);
            }
        }
    }

    #[test]
    fn replacement_must_preserve_exact_persisted_user() {
        let user = CanonicalMessage::text(MessageRole::User, "question");
        let recreated_user = CanonicalMessage::text(MessageRole::User, "question");
        let assistant = CanonicalMessage::text(MessageRole::Assistant, "answer");

        let error = prepare_history_update(
            std::slice::from_ref(&user),
            &user,
            std::slice::from_ref(&assistant),
            Some(std::slice::from_ref(&recreated_user)),
            &[changed_report()],
            &HashSet::new(),
        )
        .expect_err("replacement must preserve the stored message id");

        assert!(error.to_string().contains("exact current user message"));
    }

    #[test]
    fn packed_checkpoint_target_retains_index_and_batch_slot_after_rejection() {
        for row in [0, 1, 19_999, usize::MAX / CheckpointTarget::STRIDE] {
            for offset in 0..CheckpointTarget::BATCH {
                let mut target = CheckpointTarget::new(offset, row);
                assert!(target.reusable());
                assert_eq!((target.row(), target.offset()), (row, offset));
                target.reject();
                assert!(!target.reusable());
                assert_eq!((target.row(), target.offset()), (row, offset));
            }
        }
        assert_eq!(size_of::<CheckpointTarget>(), size_of::<usize>());
    }

    #[cfg(unix)]
    #[test]
    fn dense_checkpoint_validates_a_late_invalid_row_before_moving_anything() {
        use crate::model_standard::ContentPart;
        use std::os::unix::ffi::OsStringExt;

        for shared in [false, true] {
            let mut rows = (0..65)
                .map(|i| CanonicalMessage::text(MessageRole::Assistant, i.to_string()))
                .collect::<Vec<_>>();
            let mut durable = crate::core::session_journal::redacted_history(&rows).unwrap();
            durable.rotate_left(3);
            durable[0].name = Some("must not be installed".into());
            rows.last_mut().unwrap().parts[0].payload = ContentPart::FileRef {
                path: std::ffi::OsString::from_vec(vec![0xff]).into(),
                content: None,
            };
            let expected = rows.clone();
            let mut history = Arc::new(rows);
            let reader = shared.then(|| history.clone());
            let original = Arc::as_ptr(&history);
            let old_first_body = history[0].parts.as_ptr();

            assert!(super::refresh_committed_history(&mut history, durable).is_err());
            assert_eq!(Arc::as_ptr(&history), original);
            assert_eq!(history[0].parts.as_ptr(), old_first_body);
            assert_eq!(*history, expected);
            if let Some(reader) = reader {
                assert!(Arc::ptr_eq(&history, &reader));
            }
        }
    }

    #[test]
    fn replacement_can_keep_generated_summary_after_current_user() {
        let user = CanonicalMessage::text(MessageRole::User, "question");
        let summary = CanonicalMessage::text(MessageRole::User, "compacted summary");
        let assistant = CanonicalMessage::text(MessageRole::Assistant, "answer");
        let replacement = vec![user.clone(), summary.clone()];

        let reports = [changed_report()];
        let update = prepare_history_update(
            std::slice::from_ref(&user),
            &user,
            std::slice::from_ref(&assistant),
            Some(&replacement),
            &reports,
            &HashSet::new(),
        )
        .expect("compacted history update");

        assert!(update.latest_since(0).is_some());
        assert_eq!(update.final_messages, vec![user, summary, assistant]);
    }

    #[test]
    fn new_messages_reject_repeated_user_prompt() {
        let user = CanonicalMessage::text(MessageRole::User, "question");

        let error = prepare_history_update(
            std::slice::from_ref(&user),
            &user,
            std::slice::from_ref(&user),
            None,
            &[],
            &HashSet::new(),
        )
        .expect_err("workflow must return only assistant/tool messages");

        assert!(error.to_string().contains("non-persistent turn role User"));
    }

    #[test]
    fn failed_replacement_without_an_answer_preserves_the_same_validation_boundary() {
        let user = CanonicalMessage::text(MessageRole::User, "question");
        let summary = CanonicalMessage::text(MessageRole::User, "completed summary");
        let replacement = vec![user.clone(), summary];
        let allowed = HashSet::new();
        let original = std::slice::from_ref(&user);
        let unchanged = HistoryCompactionReport::unchanged(1, None);
        let mut progress = WorkflowHistoryUpdate::new(vec![])
            .with_history_replacement(replacement.clone())
            .with_compactions(vec![
                changed_report(),
                unchanged.clone(),
                changed_report(),
                unchanged,
            ]);
        let update = prepare_progress(original, &user, &progress, &allowed).unwrap();
        assert_eq!(update.final_messages, replacement);
        assert_eq!(update.changed_count, 2);
        assert!(std::ptr::eq(
            update.latest_since(2).unwrap(),
            &progress.compactions[2]
        ));
        assert!(update.latest_since(3).is_none());
        assert!(
            prepare_history_update(
                original,
                &user,
                &[],
                Some(&replacement),
                &[changed_report()],
                &allowed
            )
            .is_err()
        );
        progress.compactions.clear();
        assert!(prepare_progress(original, &user, &progress, &allowed).is_err());
        progress.history_replacement = None;
        assert!(prepare_progress(original, &user, &progress, &allowed).is_err());
        progress
            .new_messages
            .push(CanonicalMessage::text(MessageRole::User, "injected"));
        assert!(prepare_progress(original, &user, &progress, &allowed).is_err());
    }
}
