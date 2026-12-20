//! Uniqueness within the current conversation (not all parts ever observed).
#[cfg(test)]
mod tests;

use super::*;
use proteus_contracts::domain::MessageId;
use std::collections::HashSet;

#[derive(Clone, Debug, Default)]
pub(super) struct ActiveIds {
    messages: HashSet<MessageId>,
    parts: HashSet<PartId>,
}

impl JournalValidationState {
    pub(super) fn check_captured_active_ids(&mut self, index: usize) -> Result<()> {
        // An aliased index must not be mutated or copied for this fast path.
        if let Some(message) = self.history.get(index)
            && let [part] = message.parts.as_slice()
            && let Some(ids) = self.active_ids.as_mut().and_then(Arc::get_mut)
            && ids.messages.insert(message.id)
            && ids.parts.insert(part.part_id)
        {
            return Ok(());
        }
        // Rebuild without using the old index, including a partial insertion
        // above. This reports the first collision in history order.
        self.check_active_ids(None)
    }

    /// Same row order as checking a fully materialized append. The streaming
    /// fold may validate the borrowed tail before transferring its owners.
    pub(super) fn check_owned_append_ids(&mut self, appended: &[CanonicalMessage]) -> Result<()> {
        let previous = self.active_ids.take();
        let prefix = if previous.is_none() {
            self.history.as_slice()
        } else {
            &[]
        };
        Self::validate_index(&mut self.active_ids, previous, prefix, appended)
    }

    pub(super) fn check_replacement_ids(&mut self, messages: &[CanonicalMessage]) -> Result<()> {
        self.active_ids = None;
        Self::validate_index(&mut self.active_ids, None, &[], messages)
    }

    // A rebase literally copies this prefix from the previous history. Remove
    // only the old suffix; check_active_ids will validate its replacement in
    // order, or rebuild the whole index if none was available after restore.
    pub(super) fn retain_prefix_ids(&mut self, prefix_len: usize) {
        if let Some(ids) = &mut self.active_ids {
            let ids = Arc::make_mut(ids);
            for message in &self.history[prefix_len..] {
                ids.messages.remove(&message.id);
                message.parts.for_each_binding(|part_id, _, _| {
                    ids.parts.remove(&part_id);
                });
            }
        }
    }

    pub(super) fn check_active_ids(&mut self, appended: Option<usize>) -> Result<()> {
        // Take the index before checking. A rejected mutation can leave the
        // history invalid; the next operation must then check the whole history.
        let previous = self.active_ids.take();
        let (previous, rows) = match (appended, previous) {
            (Some(count), Some(ids)) => (Some(ids), &self.history[self.history.len() - count..]),
            _ => (None, self.history.as_slice()),
        };
        Self::validate_index(&mut self.active_ids, previous, &[], rows)
    }

    /// Publish an index only after both ordered spans pass validation.
    fn validate_index(
        destination: &mut Option<Arc<ActiveIds>>,
        previous: Option<Arc<ActiveIds>>,
        prefix: &[CanonicalMessage],
        rows: &[CanonicalMessage],
    ) -> Result<()> {
        let mut ids = previous.unwrap_or_default();
        let writable = Arc::make_mut(&mut ids);
        writable.extend(prefix)?;
        writable.extend(rows)?;
        *destination = Some(ids);
        Ok(())
    }
}

impl ActiveIds {
    fn extend(&mut self, messages: &[CanonicalMessage]) -> Result<()> {
        for message in messages {
            if !self.messages.insert(message.id) {
                bail!(
                    "active history contains duplicate message id {}",
                    message.id
                );
            }
            let mut duplicate = None;
            message.parts.for_each_binding(|part_id, _, _| {
                if duplicate.is_none() && !self.parts.insert(part_id) {
                    duplicate = Some(part_id);
                }
            });
            if let Some(part_id) = duplicate {
                bail!(
                    "active history contains duplicate part id {} at message {}",
                    part_id,
                    message.id,
                );
            }
        }
        Ok(())
    }
}
