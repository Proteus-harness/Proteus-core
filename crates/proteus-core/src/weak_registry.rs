//! Amortized cleanup for caller-locked registries that do not own their entries.
use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

const SMALL_REGISTRY: usize = 16;
const MAX_SWEEP_AGE: Duration = Duration::from_secs(1);

pub(crate) struct WeakRegistry<K, V> {
    entries: HashMap<K, Weak<V>>,
    sweep_after: usize,
    last_sweep: Option<Instant>,
}

impl<K, V> Default for WeakRegistry<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            sweep_after: 0,
            last_sweep: None,
        }
    }
}

impl<K: Eq + Hash, V> WeakRegistry<K, V> {
    pub(crate) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<Arc<V>>
    where
        K: Borrow<Q>,
    {
        self.entries.get(key).and_then(Weak::upgrade)
    }

    /// Insert after a miss while still holding the caller's registry lock.
    pub(crate) fn insert_new(&mut self, key: K, make: impl FnOnce() -> Arc<V>) -> Arc<V> {
        self.sweep_if_due(Instant::now());
        let handle = make();
        self.entries.insert(key, Arc::downgrade(&handle));
        handle
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    fn sweep_if_due(&mut self, now: Instant) {
        let len = self.entries.len();
        if len >= SMALL_REGISTRY
            && len < self.sweep_after
            && self
                .last_sweep
                .is_some_and(|last| now.saturating_duration_since(last) < MAX_SWEEP_AGE)
        {
            return;
        }
        // The caller-owned lock prevents concurrent replacement. Keep small
        // registries tidy but don't rescan every live entry for each insertion
        // in a burst. A later miss can reclaim retired gates even at low churn.
        self.entries.retain(|_, gate| gate.strong_count() != 0);
        let remaining = self.entries.len();
        if self.entries.capacity() > SMALL_REGISTRY * 4 && remaining <= self.entries.capacity() / 4
        {
            self.entries.shrink_to(SMALL_REGISTRY.max(remaining * 2));
        }
        self.sweep_after = SMALL_REGISTRY.max(remaining.saturating_add(remaining / 2));
        self.last_sweep = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_miss_reclaims_a_large_retired_registry() {
        let mut registry = WeakRegistry::default();
        let active: Vec<_> = (0..512)
            .map(|i| registry.insert_new(i, || Arc::new(i)))
            .collect();
        let survivor = Arc::clone(&active[0]);
        drop(active);
        registry.last_sweep = Some(Instant::now() - MAX_SWEEP_AGE);
        let _fresh = registry.insert_new(512, || Arc::new(512));
        assert!(Arc::ptr_eq(&survivor, &registry.get(&0).unwrap()));
        assert_eq!(registry.len(), 2);
        assert!(registry.entries.capacity() <= SMALL_REGISTRY * 4);
    }
}
