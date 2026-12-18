use super::*;
use crate::path_gates::PathGates;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::sync::Mutex;

pub(in crate::app_server) fn path_lock(path: &Path) -> Result<Arc<Mutex<()>>> {
    static LOCKS: OnceLock<StdMutex<PathGates>> = OnceLock::new();
    let key = crate::app_server::path_utils::config_file_identity(path)?
        .ok_or_else(|| anyhow!("cannot resolve config path {}", path.display()))?;
    let mut locks = LOCKS
        .get_or_init(StdMutex::default)
        .lock()
        .map_err(|_| anyhow!("config path lock registry poisoned"))?;
    Ok(locks.gate(key))
}
