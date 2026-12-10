//! Content addresses shared by storage contracts.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageBlobRef {
    pub sha256: String,
    pub bytes: u64,
}
