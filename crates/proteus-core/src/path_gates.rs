//! Reuse a live gate for a caller-normalized path without owning the gate.
use crate::weak_registry::WeakRegistry;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

#[derive(Default)]
pub(crate) struct PathGates {
    gates: WeakRegistry<PathBuf, Mutex<()>>,
}

impl PathGates {
    pub(crate) fn gate(&mut self, key: impl AsRef<Path> + Into<PathBuf>) -> Arc<Mutex<()>> {
        if let Some(gate) = self.gates.get(key.as_ref()) {
            return gate;
        }
        self.gates
            .insert_new(key.into(), || Arc::new(Mutex::new(())))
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
