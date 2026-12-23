//! Uniqueness within the current conversation (not all parts ever observed).
#[cfg(test)]
mod tests;

use super::*;
use proteus_contracts::domain::MessageId;
use std::{
    collections::{HashSet, hash_map::RandomState},
    hash::{BuildHasher, Hash},
};

#[derive(Clone, Debug, Default)]
pub(super) struct ActiveIds {
    messages: ActiveSet<MessageId>,
    parts: ActiveSet<PartId>,
}

// The writer forks a candidate for each append. Flat sets are cheap for a
// short history but otherwise force a full reallocation on every fork.
#[derive(Clone, Debug)]
enum ActiveSet<T: Clone + Eq + Hash> {
    Small(HashSet<T>),
    Wide(ShardedSet<T>),
}

// Keep the ordinary HashSet representation: persistent trie nodes cost
// significantly more per UUID. A fork copies only the touched shard.
#[derive(Clone, Debug)]
struct ShardedSet<T: Clone + Eq + Hash> {
    routing: RandomState,
    shards: Box<[Arc<HashSet<T>>]>,
}

impl<T: Clone + Eq + Hash> ShardedSet<T> {
    fn new(ids: HashSet<T>) -> Self {
        const SHARDS: usize = 64;
        let routing = RandomState::new();
        let mut shards: [HashSet<T>; SHARDS] = std::array::from_fn(|_| HashSet::new());
        for id in ids {
            let slot = routing.hash_one(&id) as usize % SHARDS;
            shards[slot].insert(id);
        }
        Self {
            routing,
            shards: shards.into_iter().map(Arc::new).collect(),
        }
    }

    fn shard(&mut self, id: &T) -> &mut HashSet<T> {
        let slot = self.routing.hash_one(id) as usize % self.shards.len();
        Arc::make_mut(&mut self.shards[slot])
    }
}

impl<T: Clone + Eq + Hash> Default for ActiveSet<T> {
    fn default() -> Self {
        Self::Small(HashSet::new())
    }
}

impl<T: Clone + Eq + Hash> ActiveSet<T> {
    fn insert(&mut self, id: T) -> bool {
        const WIDE: usize = 1_024;
        match self {
            Self::Small(ids) => {
                let inserted = ids.insert(id);
                if inserted && ids.len() == WIDE {
                    *self = Self::Wide(ShardedSet::new(std::mem::take(ids)));
                }
                inserted
            }
            Self::Wide(ids) => ids.shard(&id).insert(id),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        match self {
            Self::Small(ids) => ids.len(),
            Self::Wide(ids) => ids.shards.iter().map(|set| set.len()).sum(),
        }
    }

    fn remove(&mut self, id: &T) {
        match self {
            Self::Small(ids) => {
                ids.remove(id);
            }
            Self::Wide(ids) => {
                ids.shard(id).remove(id);
            }
        }
    }
}

impl JournalValidationState {
    pub(super) fn check_captured_active_ids(&mut self, index: usize) -> Result<()> {
        // A fork may share the accepted index. Copy only the paths changed
        // by this insertion, and leave the previously accepted owner intact.
        if let Some(message) = self.history.get(index)
            && let [part] = message.parts.as_slice()
            && let Some(ids) = self.active_ids.as_mut()
        {
            let ids = Arc::make_mut(ids);
            if ids.messages.insert(message.id) && ids.parts.insert(part.part_id) {
                return Ok(());
            }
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
        if prefix_len < self.history.len()
            && let Some(ids) = &mut self.active_ids
        {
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
        // An unchanged checkpoint often shares both sets with its parent.
        // Missing indexes still pass through the full-prefix rebuild above.
        if !prefix.is_empty() || !rows.is_empty() {
            let writable = Arc::make_mut(&mut ids);
            writable.extend(prefix)?;
            writable.extend(rows)?;
        }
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
