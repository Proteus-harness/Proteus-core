//! Optional bounded delivery of already-settled typed observations.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use proteus_contracts::contracts::domain_observer::{
    DOMAIN_OBSERVER_CONTRACT_VERSION, DOMAIN_OBSERVER_METHOD, DOMAIN_OBSERVER_SLOT,
    DomainObservation, DomainObservationAck, ObservationPayload,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    core::{AppConfig, ModuleCatalog},
    process_adapters::{ProcessExportClient, ProcessExportConfig},
};

const QUEUE_CAPACITY: usize = 32;
pub(crate) const OBSERVER_CALL_MS: u64 = 2_000;

#[derive(Clone, Default)]
pub(crate) struct DomainObservers(Option<Arc<ObserverQueue>>);

struct ObserverQueue {
    subscriptions: BTreeMap<String, Arc<[ProcessExportConfig]>>,
    pending: mpsc::Sender<Delivery>,
}

struct Delivery {
    listeners: Arc<[ProcessExportConfig]>,
    observation: DomainObservation<Value>,
}

impl DomainObservers {
    pub(crate) fn from_config(config: &AppConfig, workspace: &Path) -> Result<Self> {
        let Some(settings) = &config.app_server.standalone_operations else {
            return Ok(Self::default());
        };
        if settings.observers.is_empty() {
            return Ok(Self::default());
        }
        let catalog = ModuleCatalog::from_config(config)?;
        let subscriptions = settings
            .observers
            .iter()
            .map(|(point, ids)| {
                let listeners =
                    ids.iter()
                        .map(|id| {
                            catalog.domain_observers.get(id).cloned().ok_or_else(|| {
                                anyhow::anyhow!("unknown domain observer export {id:?}")
                            })
                        })
                        .collect::<Result<Arc<[_]>>>()?;
                Ok((point.clone(), listeners))
            })
            .collect::<Result<_>>()?;
        let (queue, mut pending) = mpsc::channel::<Delivery>(QUEUE_CAPACITY);
        let workspace = Arc::new(workspace.to_owned());
        tokio::spawn(async move {
            while let Some(delivery) = pending.recv().await {
                for listener in delivery.listeners.iter() {
                    let result =
                        invoke(listener.clone(), workspace.clone(), &delivery.observation).await;
                    if let Err(error) = result {
                        eprintln!("domain observer {}: {error:#}", listener.module_id());
                    }
                }
            }
        });
        Ok(Self(Some(Arc::new(ObserverQueue {
            subscriptions,
            pending: queue,
        }))))
    }

    /// An unavailable or full queue never affects the durable result.
    pub(crate) fn publish<P: ObservationPayload>(&self, payload: impl FnOnce() -> P) {
        let Some(queue) = &self.0 else { return };
        let point = P::point();
        let Some(listeners) = queue.subscriptions.get(&point.selection_key()) else {
            return;
        };
        let Ok(permit) = queue.pending.try_reserve() else {
            return;
        };
        match serde_json::to_value(payload()) {
            Ok(payload) => permit.send(Delivery {
                listeners: listeners.clone(),
                observation: DomainObservation { point, payload },
            }),
            Err(error) => eprintln!("invalid domain observation: {error:#}"),
        }
    }
}

async fn invoke(
    export: ProcessExportConfig,
    workspace: Arc<PathBuf>,
    observation: &DomainObservation<Value>,
) -> Result<()> {
    let client = tokio::task::spawn_blocking(move || {
        ProcessExportClient::connect(
            DOMAIN_OBSERVER_SLOT,
            DOMAIN_OBSERVER_CONTRACT_VERSION,
            export,
            workspace.as_path(),
            OBSERVER_CALL_MS,
        )
    })
    .await??;
    let client = client.with_timeout_cap(Duration::from_millis(OBSERVER_CALL_MS));
    let _: DomainObservationAck = client.invoke(DOMAIN_OBSERVER_METHOD, observation).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::aggregate_lab::AggregateCompleted;

    #[derive(serde::Serialize)]
    struct OtherCompleted;

    impl ObservationPayload for OtherCompleted {
        const OWNER: &'static str = "other";
        const NAME: &'static str = "completed";
        const VERSION: u16 = 1;
    }

    #[test]
    fn unrelated_point_never_builds_payload_and_queue_is_bounded() {
        let (sender, mut receiver) = mpsc::channel(1);
        let point = AggregateCompleted::point();
        let observers = DomainObservers(Some(Arc::new(ObserverQueue {
            subscriptions: BTreeMap::from([(point.selection_key(), Arc::from([]))]),
            pending: sender,
        })));
        observers.publish::<OtherCompleted>(|| panic!("an unrelated point should be lazy"));
        assert!(receiver.try_recv().is_err());

        observers.publish(|| AggregateCompleted {
            execution_id: crate::domain::ExecutionId::from_uuid(uuid::Uuid::new_v4()),
            result: proteus_contracts::record_store::AggregateResult {
                count: 1,
                sum: 5,
                min: 5,
                max: 5,
            },
        });
        observers.publish::<AggregateCompleted>(|| panic!("full queue should be lazy"));
        assert_eq!(receiver.try_recv().unwrap().observation.point, point);
        assert!(receiver.try_recv().is_err());
    }
}
