//! Reuse a live gate for a caller-normalized path without owning the gate.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use tokio::sync::Mutex;

#[derive(Default)]
pub(crate) struct PathGates {
    gates: HashMap<PathBuf, Weak<Mutex<()>>>,
}

impl PathGates {
    pub(crate) fn gate(&mut self, key: impl AsRef<Path> + Into<PathBuf>) -> Arc<Mutex<()>> {
        if let Some(gate) = self.gates.get(key.as_ref()).and_then(Weak::upgrade) {
            return gate;
        }
        // Sweep only when inserting: a hit needs just one lookup. Holding the
        // registry's caller-owned lock prevents concurrent replacement.
        self.gates.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(Mutex::new(()));
        self.gates.insert(key.into(), Arc::downgrade(&gate));
        gate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shares_active_gates_and_discards_unowned_keys_on_insertion() {
        let mut gates = PathGates::default();
        let active = gates.gate(Path::new("active")).lock_owned().await;
        let same = gates.gate(PathBuf::from("active"));
        assert!(Arc::ptr_eq(
            tokio::sync::OwnedMutexGuard::mutex(&active),
            &same
        ));
        assert!(same.try_lock().is_err());
        for i in 0..128 {
            let other = gates.gate(PathBuf::from(format!("transient-{i}")));
            assert!(other.try_lock().is_ok());
            assert_eq!(gates.gates.len(), 2);
        }
        let lifetime = Arc::downgrade(&same);
        drop(active);
        drop(same);
        assert!(lifetime.upgrade().is_none());
        let replaced = gates.gate(Path::new("active"));
        assert_eq!(gates.gates.len(), 1);
        assert!(replaced.try_lock().is_ok());
    }
}
