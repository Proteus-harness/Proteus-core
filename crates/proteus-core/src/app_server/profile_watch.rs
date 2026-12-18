//! Cheap metadata polling with bounded-age semantic revalidation.
use super::{AppServerHandle, prepare_assembly};
use crate::{
    core::{AppConfig, ConfigInputs, agent_plugins},
    digest_hex::json_digest,
};
use anyhow::Result;
use ring::digest::{Context as Digest, SHA256};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) mod operations;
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

/// A scan's source stamps and start time always describe the same attempt.
#[derive(Default)]
struct LastProfileScan(Option<(Instant, ConfigInputs)>);

impl LastProfileScan {
    fn observed(&self) -> Option<&ConfigInputs> {
        self.0.as_ref().map(|(_, inputs)| inputs)
    }

    fn should_skip(
        &self,
        pending: bool,
        now: Instant,
        current: impl FnOnce(Option<&ConfigInputs>) -> bool,
    ) -> bool {
        metadata_allows_skip(
            pending,
            self.0.as_ref().map(|(started, _)| *started),
            now,
            || current(self.observed()),
        )
    }

    async fn load(&mut self, path: &Path, started: Instant) -> (Result<AppConfig>, &mut ConfigInputs) {
        let mut inputs = ConfigInputs::watching();
        let config = AppConfig::load_observed(Some(path), &mut inputs).await;
        // A slow scan does not earn another full interval after finishing.
        let (_, observed) = self.0.insert((started, inputs));
        (config, observed)
    }
}

#[cfg(test)]
mod tests;

#[derive(PartialEq, Eq)]
struct Fingerprint {
    config: [u8; 32],
    packages: [u8; 32],
}

impl Fingerprint {
    fn new(config: &AppConfig, cwd: &Path) -> Result<Self> {
        let mut packages = Digest::new(&SHA256);
        for documents in agent_plugins::fingerprint_documents(&config.addons, cwd) {
            // Fixed-width digests preserve package order and boundaries. Only
            // one package's metadata is live while computing the fingerprint.
            packages.update(&json_digest(&documents)?);
        }
        Ok(Self {
            config: json_digest(config)?,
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
    let (mut applied, mut plugin_paths) = {
        let config = handle.authored_profile().await;
        let Ok(applied) = Fingerprint::new(&config, &handle.cwd) else {
            return;
        };
        // Retain source paths to keep observing a last readable profile
        // when the next profile read fails. The addon settings are not needed.
        let plugin_paths = agent_plugins::configured_roots(&config.addons)
            .map(Path::to_path_buf)
            .collect::<Vec<_>>();
        (applied, plugin_paths)
    };
    let owner = std::sync::Arc::downgrade(&handle.inner);
    let stop = handle.profile_stop.clone();
    let cwd = handle.cwd.clone();
    // Keep profile preparation/publication futures off the caller's native
    // stack; this owner can be started from deeply nested transport futures.
    tokio::spawn(Box::pin(async move {
        let physical = crate::core::physical_config_path(&path);
        let mut scan = LastProfileScan::default();
        let mut seen = None;
        let mut failed = None;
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
            if scan.should_skip(pending, poll.now, |inputs| poll.inputs_current(inputs)) {
                continue;
            }
            #[cfg(test)]
            poll.wait_before_observation().await;
            poll.record_scan();
            let (config, observed) = scan.load(&path, poll.now).await;
            let input = match config {
                Ok(config) => {
                    agent_plugins::observe_inputs(
                        observed,
                        agent_plugins::configured_roots(&config.addons),
                        &cwd,
                    );
                    let fingerprint = Fingerprint::new(&config, &cwd);
                    plugin_paths = config
                        .addons
                        .plugins
                        .into_iter()
                        .map(|plugin| plugin.path)
                        .collect();
                    match fingerprint {
                        Ok(value) => Input::Valid(value),
                        Err(error) => Input::Invalid(format!("{error:#}")),
                    }
                }
                Err(error) => {
                    agent_plugins::observe_inputs(
                        observed,
                        plugin_paths.iter().map(PathBuf::as_path),
                        &cwd,
                    );
                    Input::Invalid(format!("{error:#}"))
                }
            };
            if stop.is_cancelled() {
                break;
            }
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
                let current = handle.authored_profile().await;
                expected.packages == applied.packages
                    && json_digest(&current).is_ok_and(|digest| digest == expected.config)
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
