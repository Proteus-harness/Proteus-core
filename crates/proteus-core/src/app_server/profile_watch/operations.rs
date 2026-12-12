//! One operation generation per HTTP service, independent of chat handles.
//! Observe the same profile inputs and bounded-age metadata policy as chat.
//! A replacement must be both stable and usable before publication.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use proteus_contracts::contracts::domain_observer::DOMAIN_OBSERVER_SLOT;
use tokio::sync::watch;

use super::{AppConfig, ConfigInputs, Polling, metadata_allows_skip};
use crate::{
    digest_hex::json_digest,
    standalone_operations::{AGGREGATE_SLOT, Generation},
};

type Active = Option<Arc<Generation>>;
type Fingerprint = [u8; 32];

/// Do not replace a working compute process when only unrelated chat settings
/// change. Source order, active selection and module-owned settings matter.
fn fingerprint(config: &AppConfig) -> Result<Fingerprint> {
    let settings = &config.app_server.standalone_operations;
    let selected = |slot: &str, id: &str| {
        settings.as_ref().is_some_and(|settings| match slot {
            AGGREGATE_SLOT => settings.aggregate.component() == Some(id),
            DOMAIN_OBSERVER_SLOT => settings.observers.values().flatten().any(|name| name == id),
            _ => false,
        })
    };
    let components: Vec<_> = config
        .components
        .iter()
        .filter(|(_, component)| component.exports().any(|(slot, id, _)| selected(slot, id)))
        .map(|(id, component)| (id, component.execution_identity()))
        .collect();
    let mut exports = Vec::new();
    for (slot, entries) in &config.module_config {
        for (id, value) in entries {
            if selected(slot, id) {
                exports.push((slot, id, value));
            }
        }
    }
    Ok(json_digest(&(settings, components, exports))?
        .as_ref()
        .try_into()
        .expect("SHA-256 length"))
}

#[derive(Clone)]
pub(in crate::app_server) struct Operations(Option<watch::Receiver<Active>>);

impl Operations {
    pub(in crate::app_server) fn start(
        config: &AppConfig,
        cwd: &Path,
        path: Option<&Path>,
    ) -> Result<Self> {
        // An unconfigured profile creates no extra task or channel.
        let Some(first) = Generation::from_config(config, cwd)? else {
            return Ok(Self(None));
        };
        let (publisher, receiver) = watch::channel(Some(first));
        if let Some(path) = path {
            let applied = fingerprint(config)?;
            tokio::spawn(watch_profile(publisher, applied, cwd.into(), path.into()));
        }
        Ok(Self(Some(receiver)))
    }

    pub(in crate::app_server) fn snapshot(&self) -> Active {
        self.0.as_ref()?.borrow().clone()
    }
}

async fn watch_profile(
    publisher: watch::Sender<Active>,
    mut applied: Fingerprint,
    cwd: PathBuf,
    path: PathBuf,
) {
    let mut polling = Polling::new();
    let mut inputs = None;
    let mut last_scan = None;
    let mut pending = None;
    let mut failed = None;
    let mut invalid = None;
    loop {
        let poll = tokio::select! {
            _ = publisher.closed() => return,
            poll = polling.next() => match poll {
                Some(poll) => poll,
                None => return,
            },
        };
        let source_current = poll.inputs_current(inputs.as_ref());
        if metadata_allows_skip(pending.is_some(), last_scan, poll.now, || source_current) {
            continue;
        }
        // Re-saving a rejected selection is an explicit retry, even if the
        // profile bytes are unchanged after a package was repaired.
        if !source_current {
            failed = None;
        }
        last_scan = Some(poll.now);
        let mut observed = ConfigInputs::watching();
        let candidate = AppConfig::load_observed(Some(&path), &mut observed)
            .await
            .and_then(|config| Ok((fingerprint(&config)?, config)));
        inputs = Some(observed);
        let (key, config) = match candidate {
            Ok(candidate) => candidate,
            Err(error) => {
                pending = None;
                failed = None;
                let diagnostic = format!("{error:#}");
                if invalid.as_ref() != Some(&diagnostic) {
                    eprintln!("standalone operations kept their profile: {diagnostic}");
                    invalid = Some(diagnostic);
                }
                continue;
            }
        };
        invalid = None;
        if key == applied {
            pending = None;
            failed = None;
            continue;
        }
        if failed == Some(key) {
            pending = None;
            continue;
        }
        // A partially saved profile can briefly parse. Require a second
        // matching observation before connecting or retiring any generation.
        if pending != Some(key) {
            pending = Some(key);
            continue;
        }
        pending = None;
        let prepare = async {
            let generation = Generation::from_config(&config, &cwd)?;
            if let Some(generation) = &generation {
                generation.preflight().await?;
            }
            Ok::<_, anyhow::Error>(generation)
        };
        let candidate = tokio::select! {
            _ = publisher.closed() => return,
            result = prepare => result,
        };
        // Do not publish a stale selection after a long handshake.
        if !inputs.as_ref().is_some_and(ConfigInputs::is_current) {
            continue;
        }
        match candidate {
            Ok(generation) => {
                if publisher.send(generation).is_err() {
                    return;
                }
                applied = key;
                failed = None;
            }
            Err(error) => {
                failed = Some(key);
                eprintln!("standalone operations rejected a profile change: {error:#}");
            }
        }
    }
}
