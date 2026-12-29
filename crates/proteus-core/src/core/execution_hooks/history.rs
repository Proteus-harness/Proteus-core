//! Invocation-local, reversible substitution of settled canonical messages.
//! The hook owns visibility policy. It never names a file, lease or session to
//! read; references resolve only against the pinned rows in this execution.
use super::RuntimeHookChain;
use crate::{
    contracts::{
        ExecutionAttribution, HISTORY_REF_KEY, HistoryIndexPage, HistoryRowIdentity,
        HistorySelection, HistorySelectionQuery, HookEvent, HookEventKind, HookHandler, HookInput,
        WorkflowHistoryInterruption,
    },
    domain::MessageId,
    model_standard::{CanonicalMessage, MessageMetadata, MessageParts, MessageRole},
};
use anyhow::{Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

// Stay below the small default frame even if every ID is distinct. A peer
// with a smaller frame can decline the hint and use the ordinary chunk path.
const MAX_INDEX_ROWS: usize = 32_768;

pub(super) struct IndexedHistory {
    attribution: ExecutionAttribution,
    entries: Vec<Entry>,
    reserved: HashSet<crate::domain::PartId>,
}

struct Entry {
    index: usize,
    reference: MessageMetadata,
    original: CanonicalMessage,
}

impl Entry {
    // The projected row differs only in its empty parts and reference metadata.
    // Keep one envelope; compare every field, even on a reused message ID.
    fn matches(&self, row: &CanonicalMessage) -> bool {
        self.original
            .matches_history_reference(row, &self.reference)
    }
}

fn is_ref(message: &CanonicalMessage) -> bool {
    message.metadata.is_history_ref()
}

impl IndexedHistory {
    pub(super) fn bind(
        attribution: ExecutionAttribution,
        revision: u64,
        rows: &[CanonicalMessage],
        plan: HistorySelection,
        interruptions: &[WorkflowHistoryInterruption],
    ) -> Result<Self> {
        ensure!(
            plan.revision == revision,
            "history selection changed revision"
        );
        // Do not let a peer's unchecked range lengths size the allocation.
        let count = plan
            .hidden
            .iter()
            .fold(0usize, |n, r| n.saturating_add(r.len()));
        ensure!(count <= rows.len(), "invalid projected row count");
        let mut entries = Vec::with_capacity(count);
        let protected: HashSet<_> = interruptions
            .iter()
            .flat_map(|i| [i.turn_id, i.after_message_id])
            .collect();
        let mut end = 0;
        for range in plan.hidden {
            ensure!(
                !range.is_empty() && range.start >= end && range.end < rows.len(),
                "invalid interval in projected history"
            );
            end = range.end;
            if rows[range.clone()]
                .iter()
                .any(|row| protected.contains(&row.id))
            {
                continue;
            }
            for index in range {
                let row = &rows[index];
                ensure!(
                    matches!(row.role, MessageRole::Assistant | MessageRole::Tool),
                    "history projection cannot hide user or instruction rows"
                );
                let reference = serde_json::json!({ (HISTORY_REF_KEY):
                    HistoryRowIdentity::from_message(row)?.sha256 })
                .into();
                entries.push(Entry {
                    index,
                    reference,
                    original: row.clone(),
                });
            }
        }
        ensure!(
            !entries.is_empty(),
            "no projection outside interruption anchors"
        );
        validate_pairs(rows, &entries)?;
        let mut reserved = HashSet::new();
        for entry in &entries {
            entry.original.parts.for_each_binding(|id, _, _| {
                reserved.insert(id);
            });
        }
        Ok(Self {
            attribution,
            entries,
            reserved,
        })
    }

    pub(super) fn project(&self, rows: &mut [CanonicalMessage]) -> Result<()> {
        // ACKs may have a carried result or new steering after the prefix.
        // Never elide an edited row, even if its message UUID was reused.
        for entry in &self.entries {
            ensure!(
                rows.get(entry.index) == Some(&entry.original),
                "acknowledged history no longer matches the projected prefix"
            );
        }
        // Empty parts are immutable under sharing; an edit detaches one row.
        let empty = MessageParts::default();
        for entry in &self.entries {
            let row = &mut rows[entry.index];
            row.parts = empty.clone();
            row.metadata = entry.reference.clone();
        }
        Ok(())
    }

    fn check(&self, rows: &[CanonicalMessage]) -> Result<bool> {
        // Context/steering can add rows. Relative order and identity of *all*
        // reference slots must survive, even after a worker restarts.
        let mut entries = self.entries.iter();
        let mut found = false;
        let mut ids = HashSet::new();
        for row in rows {
            ensure!(ids.insert(row.id), "duplicate message in indexed request");
            if !is_ref(row) {
                self.check_parts(row)?;
                continue;
            }
            found = true;
            ensure!(
                entries.next().is_some_and(|entry| entry.matches(row)),
                "unknown or reordered history reference"
            );
        }
        ensure!(
            !found || entries.next().is_none(),
            "incomplete history references"
        );
        Ok(found)
    }

    fn check_parts(&self, row: &CanonicalMessage) -> Result<()> {
        let mut intersects = false;
        row.parts
            .for_each_binding(|id, _, _| intersects |= self.reserved.contains(&id));
        ensure!(
            !intersects,
            "projected request reused an archived part identity"
        );
        Ok(())
    }

    pub(super) fn check_model_output(&self, rows: &[CanonicalMessage]) -> Result<()> {
        for row in rows {
            ensure!(
                !is_ref(row),
                "hook returned an unresolved history reference"
            );
            self.check_parts(row)?;
        }
        Ok(())
    }

    pub(super) fn restore(&self, rows: &mut [CanonicalMessage]) -> Result<()> {
        if rows.iter().any(is_ref) && self.check(rows)? {
            for (row, entry) in rows.iter_mut().filter(|row| is_ref(row)).zip(&self.entries) {
                *row = entry.original.clone();
            }
        }
        Ok(())
    }

    pub(super) fn restore_event(&self, event: &mut HookEvent) -> Result<()> {
        match event {
            HookEvent::BeforeContext { input, output, .. } => {
                self.restore(&mut input.messages)?;
                self.restore(&mut output.messages)
            }
            HookEvent::BeforeModel { request, .. } => self.restore(&mut request.messages),
            _ => Ok(()),
        }
    }
}

// Every hidden call must have exactly one subsequent hidden result. Include
// visible rows when checking duplicates, without faulting in archived bodies.
fn validate_pairs(rows: &[CanonicalMessage], entries: &[Entry]) -> Result<()> {
    let mut pairs = HashMap::new();
    for entry in entries {
        entry.original.parts.for_each_binding(|_, call, result| {
            if let Some(id) = call.or(result) {
                pairs.insert(id, (None, None));
            }
        });
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let mut valid = true;
    let mut hidden = entries.iter().peekable();
    for (index, row) in rows.iter().enumerate() {
        let selected = hidden.next_if(|e| e.index == index).is_some();
        row.parts.for_each_binding(|_, call, result| {
            if let Some(pair) = call.or(result).and_then(|id| pairs.get_mut(id)) {
                valid &= selected
                    && if call.is_some() {
                        row.role == MessageRole::Assistant && pair.0.replace(index).is_none()
                    } else {
                        row.role == MessageRole::Tool && pair.1.replace(index).is_none()
                    };
            }
        });
    }
    ensure!(
        valid
            && pairs
                .values()
                .all(|&(a, b)| matches!((a,b), (Some(i), Some(j)) if i < j)),
        "incomplete or ambiguous projected tool exchange"
    );
    Ok(())
}

impl RuntimeHookChain {
    pub(super) async fn select_prefix(
        &self,
        attribution: ExecutionAttribution,
        cwd: &Path,
        revision: u64,
        rows: &mut [CanonicalMessage],
        interruptions: &[WorkflowHistoryInterruption],
    ) -> Result<bool> {
        use HookEventKind::{BeforeContext, BeforeModel};
        if self.full_trace
            || self.history.get().is_some()
            || rows.len() < 2
            || rows.len() > MAX_INDEX_ROWS
            || rows.last().is_none_or(|m| m.role != MessageRole::User)
            || attribution.agent.is_none()
            || attribution.execution_id != self.scope.execution_id
        {
            return Ok(false);
        }
        let mut subscribers = self
            .handlers
            .iter()
            .filter(|(id, _)| self.receives(id, BeforeContext) || self.receives(id, BeforeModel));
        let Some((id, hook)) = subscribers.next() else {
            return Ok(false);
        };
        if subscribers.next().is_some()
            || !self.receives(id, BeforeContext)
            || !self.receives(id, BeforeModel)
            || !hook.indexes_history()
            || !hook.projects_model_context()
            || hook.needs_conversation()
        {
            return Ok(false);
        }
        let mut unique = HashSet::<MessageId>::with_capacity(rows.len());
        let mut index = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            if !unique.insert(row.id) || is_ref(row) {
                return Ok(false);
            }
            index.push(HistoryRowIdentity::from_message(row)?);
        }
        drop(unique);
        let query = HistorySelectionQuery {
            cwd: cwd.into(),
            attribution,
            revision,
            rows: index,
        };
        // This is an optional read-only optimization. A miss cannot authorize
        // omission. Never retry a canceled invocation on the heavyweight path.
        let selection = self.query_index(hook.as_ref(), query, rows).await;
        ensure!(
            !self.scope.cancellation.is_cancelled(),
            "history selection canceled"
        );
        let Ok(Some(selection)) = selection else {
            return Ok(false);
        };
        if selection.hidden.is_empty() {
            return Ok(false);
        }
        let Ok(bound) = IndexedHistory::bind(attribution, revision, rows, selection, interruptions)
        else {
            return Ok(false);
        };
        self.history
            .set(bound)
            .map_err(|_| anyhow::anyhow!("history already bound"))?;
        self.history.get().expect("bound above").project(rows)?;
        Ok(true)
    }

    async fn query_index(
        &self,
        hook: &dyn HookHandler,
        query: HistorySelectionQuery,
        rows: &[CanonicalMessage],
    ) -> Result<Option<HistorySelection>> {
        let cancel = &self.scope.cancellation;
        let response = hook.select_history_borrowed(&query, cancel).await?;
        if !matches!(&response, Some(s) if s.revision == query.revision && s.hidden.is_empty()) {
            return Ok(response);
        }
        // One page in flight. A single large row consumes its own frame; a
        // different snapshot, rejection or cancellation abandons this pass.
        let mut start = 0;
        while start < rows.len() {
            ensure!(!cancel.is_cancelled(), "history indexing canceled");
            let end = prime_page_end(rows, start);
            let page = HistoryIndexPage {
                cwd: query.cwd.clone(),
                attribution: query.attribution,
                revision: query.revision,
                start,
                total: rows.len(),
                messages: rows[start..end].to_vec(),
            };
            if !hook.prime_history(page, cancel).await? {
                return Ok(None);
            }
            start = end;
        }
        crate::release_unused_allocator_pages();
        hook.select_history(query, cancel).await
    }

    pub(super) fn check_refs(&self, input: &HookInput) -> Result<Option<&IndexedHistory>> {
        let rows = match &input.event {
            HookEvent::BeforeContext { input, .. } => &input.messages,
            HookEvent::BeforeModel { request, .. } => &request.messages,
            _ => return Ok(None),
        };
        if !rows.iter().any(is_ref) {
            return Ok(None);
        }
        let bound = self
            .history
            .get()
            .ok_or_else(|| anyhow::anyhow!("unbound history reference"))?;
        ensure!(
            input.attribution == bound.attribution,
            "history reference belongs to another execution"
        );
        bound.check(rows)?;
        Ok(Some(bound))
    }
}

fn prime_page_end(rows: &[CanonicalMessage], start: usize) -> usize {
    let mut end = start;
    let mut budget = 4 * 1024 * 1024;
    for row in rows[start..].iter().take(256) {
        // The selection query just hashed the canonical JSON. Do not fault
        // the body back in solely for sizing. Sending the actual page still
        // reads and verifies the contents, including oversize singletons.
        let len = if let Some(bytes) = row.cached_history_json_len() {
            bytes
        } else if row
            .parts
            .stored_plain_body_bytes()
            .is_some_and(|n| n >= budget)
        {
            usize::MAX
        } else {
            crate::json_size::encoded_len(row, budget).unwrap_or(usize::MAX)
        };
        if len >= budget {
            end += usize::from(start == end);
            break;
        }
        end += 1;
        budget -= len + 1;
    }
    end
}

#[cfg(test)]
mod prime_page_tests {
    use super::*;

    #[test]
    fn cached_prime_lengths_respect_the_exact_json_boundary_and_edits() {
        let first = CanonicalMessage::text(MessageRole::Assistant, "\t\"\n🦀".repeat(1200));
        let second = CanonicalMessage::text(MessageRole::Assistant, "");
        let room = 4 * 1024 * 1024 - serde_json::to_vec(&[&first, &second]).unwrap().len();
        let mut rows = [
            first,
            CanonicalMessage::text(MessageRole::Assistant, "x".repeat(room)),
        ];
        assert_eq!(prime_page_end(&rows, 0), 2);
        for row in &rows {
            HistoryRowIdentity::from_message(row).unwrap();
            assert_eq!(
                row.cached_history_json_len(),
                Some(serde_json::to_vec(row).unwrap().len())
            );
        }
        assert_eq!(prime_page_end(&rows, 0), 2);
        rows[0].name = Some("escaped\n".to_string());
        assert_eq!(prime_page_end(&rows, 0), 1);
    }

    #[test]
    fn prime_planner_separates_oversize_cold_singletons_and_keeps_row_count_limit() {
        use crate::model_standard::{ContentPart, HistoryPages};

        let mut rows: Vec<_> = (0..258)
            .map(|_| CanonicalMessage::text(MessageRole::User, "small"))
            .collect();
        rows.push(CanonicalMessage::text(
            MessageRole::Assistant,
            "x".repeat(4 * 1024 * 1024),
        ));
        rows.push(CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: crate::domain::ToolResult::ok("read".into(), "\t".repeat(3 * 1024 * 1024)),
            }],
        ));
        rows.push(CanonicalMessage::text(MessageRole::User, "tail"));
        HistoryPages::default().evict(&mut rows).unwrap();
        assert!(rows[258].parts.is_cold() && rows[259].parts.is_cold());
        assert_eq!(prime_page_end(&rows, 0), 256);
        assert_eq!(prime_page_end(&rows, 256), 258);
        assert_eq!(prime_page_end(&rows, 258), 259);
        // The exact encoded length includes escapes even on a cold row
        // whose raw body is below the limit.
        assert_eq!(prime_page_end(&rows, 259), 260);
        assert_eq!(prime_page_end(&rows, 260), 261);
        assert!(rows[258].parts.is_cold() && rows[259].parts.is_cold());
    }
}
