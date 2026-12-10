//! Cheap metadata polling with bounded-age semantic revalidation.
use super::{AppServerHandle, prepare_assembly};
use crate::core::{AppConfig, ConfigInputs};
use anyhow::Result;
use ring::digest::{Context as Digest, SHA256};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod polling;
use polling::Polling;

// Provisional idle-cost/latency tradeoff; this is not a scheduler deadline.
const MAX_SEMANTIC_SCAN_AGE: Duration = Duration::from_secs(3);

fn metadata_allows_skip(
    pending: bool,
    last_scan_started: Option<Instant>,
    now: Instant,
    inputs_current: impl FnOnce() -> bool,
) -> bool {
    !pending
        && last_scan_started
            .is_some_and(|last| now.saturating_duration_since(last) < MAX_SEMANTIC_SCAN_AGE)
        && inputs_current()
}

#[cfg(test)]
mod tests;

#[derive(PartialEq, Eq)]
struct Fingerprint {
    config: [u8; 32],
    packages: [u8; 32],
}

// Feed long string fragments directly to SHA-256 and coalesce small JSON
// tokens. Ordinary short documents use the same small initial buffer as to_vec.
fn json_digest(value: &impl serde::Serialize) -> Result<ring::digest::Digest> {
    const CHUNK: usize = 4096;
    struct Writer {
        context: Digest,
        pending: Vec<u8>,
    }
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > CHUNK - self.pending.len() {
                self.flush()?;
            }
            if bytes.len() >= CHUNK {
                self.context.update(bytes);
            } else {
                self.pending.extend_from_slice(bytes);
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.context.update(&self.pending);
            self.pending.clear();
            Ok(())
        }
    }
    let mut writer = Writer {
        context: Digest::new(&SHA256),
        pending: Vec::with_capacity(128),
    };
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    Ok(writer.context.finish())
}

fn config_digest(config: &AppConfig) -> Result<[u8; 32]> {
    let hash = json_digest(config)?;
    Ok(hash.as_ref().try_into().expect("SHA-256 length"))
}

impl Fingerprint {
    fn new(config: &AppConfig, cwd: &Path) -> Result<Self> {
        let mut packages = Digest::new(&SHA256);
        for documents in crate::core::agent_plugins::fingerprint_documents(&config.addons, cwd) {
            // Fixed-width digests preserve package order and boundaries. Only
            // one package's metadata is live while computing the fingerprint.
            packages.update(json_digest(&documents)?.as_ref());
        }
        Ok(Self {
            config: config_digest(config)?,
            packages: packages
                .finish()
                .as_ref()
                .try_into()
                .expect("SHA-256 length"),
        })
    }
}

#[derive(PartialEq, Eq)]
enum Input {
    Valid(Fingerprint),
    Invalid(String),
}

pub(super) async fn start(handle: &AppServerHandle) {
    let Some(path) = handle.config_path.clone() else {
        return;
    };
    start_with_polling(handle, path, Polling::new()).await;
}

async fn start_with_polling(handle: &AppServerHandle, path: PathBuf, mut polling: Polling) {
    let (mut applied, mut addons) = {
        let config = handle.config.read().await.clone();
        let Ok(applied) = Fingerprint::new(&config, &handle.cwd) else {
            return;
        };
        (applied, config.addons.clone())
    };
    let owner = std::sync::Arc::downgrade(&handle.inner);
    let stop = handle.profile_stop.clone();
    let cwd = handle.cwd.clone();
    // Keep profile preparation/publication futures off the caller's native
    // stack; this owner can be started from deeply nested transport futures.
    tokio::spawn(Box::pin(async move {
        let physical = crate::core::physical_config_path(&path);
        let mut last_scan_started = None;
        let mut seen = None;
        let mut failed = None;
        let mut inputs: Option<ConfigInputs> = None;
        let mut pending = false;
        let mut source_seen = physical.exists();
        loop {
            let mut poll = tokio::select! {
                _ = stop.cancelled() => break,
                poll = polling.next() => match poll {
                    Some(poll) => poll,
                    None => break,
                },
            };
            if stop.is_cancelled() || owner.strong_count() == 0 {
                break;
            }
            if !source_seen && !physical.exists() {
                continue;
            };
            source_seen = true;
            if metadata_allows_skip(pending, last_scan_started, poll.now, || {
                poll.inputs_current(inputs.as_ref())
            }) {
                continue;
            }
            // Only actual semantic attempts advance the age, including failures.
            // A slow attempt does not earn another full interval after finishing.
            last_scan_started = Some(poll.now);
            #[cfg(test)]
            poll.wait_before_observation().await;
            poll.record_scan();
            let mut observed = ConfigInputs::watching();
            let input = match AppConfig::load_observed(Some(&path), &mut observed).await {
                Ok(config) => {
                    observed.observe_plugins(&config.addons, &cwd);
                    let fingerprint = Fingerprint::new(&config, &cwd);
                    addons = config.addons;
                    match fingerprint {
                        Ok(value) => Input::Valid(value),
                        Err(error) => Input::Invalid(format!("{error:#}")),
                    }
                }
                Err(error) => {
                    observed.observe_plugins(&addons, &cwd);
                    Input::Invalid(format!("{error:#}"))
                }
            };
            if stop.is_cancelled() {
                break;
            }
            inputs = Some(observed);
            // Editors may temporarily write an incomplete file. A stable failure
            // is reported once; it never replaces the last validated assembly.
            if seen.as_ref() != Some(&input) {
                seen = Some(input);
                pending = true;
                continue;
            }
            pending = false;
            // Observe the profile without keeping a session alive. Only a live
            // owner can turn a stable observation into a status or reload.
            let Some(inner) = owner.upgrade() else { break };
            let handle = AppServerHandle { inner };
            let expected = match input {
                Input::Invalid(error) => {
                    // A different stable input ends this failed reload attempt.
                    failed = None;
                    handle.set_profile_error(Some(error)).await;
                    continue;
                }
                Input::Valid(value) => value,
            };
            if expected == applied {
                handle.set_profile_error(None).await;
                failed = None;
                continue;
            }
            let already_published = {
                let current = handle.config.read().await.clone();
                expected.packages == applied.packages
                    && config_digest(&current).is_ok_and(|digest| digest == expected.config)
            };
            if already_published {
                // A UI save has already published this session; other sessions
                // still detect the file and go through normal preparation.
                applied = expected;
                failed = None;
                handle.set_profile_error(None).await;
                continue;
            }
            // The UI may have published the previously failed profile.
            // Adopt it above before suppressing a repeated background attempt.
            if failed.as_ref() == Some(&expected) {
                continue;
            };
            poll.record_refresh();
            let result = tokio::select! {
                _ = stop.cancelled() => break,
                result = refresh(&handle,&path,&expected) => result,
            };
            match result {
                Ok(true) => {
                    applied = expected;
                    failed = None;
                }
                Ok(false) => {}
                Err(error) => {
                    failed = Some(expected);
                    handle.set_profile_error(Some(format!("{error:#}"))).await;
                }
            }
        }
    }));
}

async fn refresh(handle: &AppServerHandle, path: &Path, expected: &Fingerprint) -> Result<bool> {
    let lock = super::config_builder::path_lock(path)?;
    let _guard = lock.lock_owned().await;
    let config = AppConfig::load(Some(path)).await?;
    if &Fingerprint::new(&config, &handle.cwd)? != expected {
        return Ok(false);
    };
    let assembly = prepare_assembly(config.into(), &handle.cwd, Some(path)).await?;
    let current = AppConfig::load(Some(path)).await?;
    if &Fingerprint::new(&current, &handle.cwd)? != expected {
        return Ok(false);
    };
    handle
        .publish_profile(assembly, None, || async { Ok(()) })
        .await?;
    Ok(true)
}
