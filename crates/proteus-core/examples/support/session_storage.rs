use anyhow::Result;
use proteus_core::core::{AppConfig, StorageService, configured_session_storage};
use std::path::Path;

pub fn service(cwd: &Path, id: &str) -> Result<StorageService> {
    let mut config = AppConfig::default();
    let binary = if id == "jsonl" {
        "proteus-journal-fixture"
    } else {
        "proteus-session-storage-module"
    };
    let command = std::env::var_os("PROTEUS_TEST_SESSION_STORAGE_MODULE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| binary.into());
    config.modules.session_storage = Some(id.into());
    config.components.insert(
        "fixture-storage".into(),
        serde_json::from_value(serde_json::json!({
            "command": command, "transport": {"max_frame_bytes": 134217728},
            "exports": {"session_storage": {(id): {}}},
        }))?,
    );
    configured_session_storage(&config, cwd)
}
