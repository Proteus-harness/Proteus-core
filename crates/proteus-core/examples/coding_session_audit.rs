//! Private pipe for the coding harness. Never start a runtime or acquire a writer.
use std::{
    env,
    io::{self, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use proteus_core::core::{
    AppConfig, SessionStore, config_store_root, configured_session_storage,
    list_session_summaries_for_audit,
};
use proteus_session_semantics::JournalValidationState;

#[tokio::main]
async fn main() -> Result<()> {
    let path = PathBuf::from(env::args_os().nth(1).context("expected benchmark config")?);
    let config = AppConfig::load(Some(&path)).await?;
    let cwd = env::current_dir()?;
    let storage = configured_session_storage(&config, &cwd)?;
    let root = config_store_root(&path);
    let catalog = list_session_summaries_for_audit(storage.clone(), &root, None)?;
    let [session] = catalog.as_slice() else {
        anyhow::bail!("expected one benchmark session, found {}", catalog.len());
    };
    let store = SessionStore::open(storage, session.session_dir.clone())?;
    ensure!(
        store.session_id() == session.session_id
            && store.session_dir() == session.session_dir
            && store.workspace_path()? == cwd
            && store.parent_session_id().is_none(),
        "benchmark session identity or workspace changed"
    );

    // Same canonical check as eval report, without building a second transcript.
    let records = store.load_records()?;
    JournalValidationState::validate_records(store.session_id(), &records)?;
    let header = serde_json::json!({
        "dir": store.session_dir().strip_prefix(root.join("sessions"))?,
        "session_id": store.session_id(),
        "records": records.len(),
    });
    let mut pipe = io::BufWriter::new(io::stdout().lock());
    writeln!(pipe, "{header}")?;
    for record in records {
        serde_json::to_writer(&mut pipe, &record)?;
        writeln!(pipe)?;
    }
    pipe.flush()?;
    Ok(())
}
