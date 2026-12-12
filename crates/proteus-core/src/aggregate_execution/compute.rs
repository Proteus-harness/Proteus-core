//! The operation owns a single selected implementation for the whole call.
//! A saved read never constructs a client or starts a computation.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, ensure};
use proteus_contracts::{
    aggregate_lab::AggregateBatch,
    record_store::{AggregateResult, execution_log::AggregateImplementation},
};
use proteus_kernel::ExecutionScope;
use proteus_module_sdk::aggregate::Aggregate;
use tokio::sync::OnceCell;

use super::{Implementation, provider};
use crate::{
    core::{ModuleCatalog, StandaloneAggregate, UnaryProcessClient},
    process_adapters::ProcessExportConfig,
};

const DEFAULT_CALL_MS: u64 = 3_000;

/// Prepared, immutable component descriptors. Keep the handshake lazy on
/// cold startup so a read still works when the original producer is offline.
pub(crate) enum Selection {
    Builtin(Implementation),
    Component {
        export: ProcessExportConfig,
        cwd: PathBuf,
        connection: OnceCell<Arc<Connected>>,
    },
}

impl Selection {
    pub(crate) fn new(
        implementation: &StandaloneAggregate,
        catalog: &ModuleCatalog,
        cwd: &Path,
    ) -> Result<Self> {
        Ok(match implementation {
            StandaloneAggregate::Fold => Self::Builtin(Implementation::Fold),
            StandaloneAggregate::Sorted => Self::Builtin(Implementation::Sorted),
            StandaloneAggregate::Component(id) => Self::Component {
                export: catalog.unary.select::<Aggregate>(id)?,
                cwd: cwd.into(),
                connection: OnceCell::new(),
            },
        })
    }

    pub(crate) async fn bind(&self) -> Result<Computation> {
        match self {
            Self::Builtin(implementation) => Ok((*implementation).into()),
            Self::Component {
                export,
                cwd,
                connection,
            } => {
                let client = connection
                    .get_or_try_init(|| {
                        let export = export.clone();
                        let cwd = cwd.clone();
                        async move {
                            tokio::task::spawn_blocking(move || -> Result<_> {
                                let binding_sha256 = export.execution_key(&cwd)?;
                                let client =
                                    UnaryProcessClient::connect(export, &cwd, DEFAULT_CALL_MS)?;
                                Ok(Arc::new(Connected {
                                    client,
                                    binding_sha256,
                                }))
                            })
                            .await?
                        }
                    })
                    .await?;
                Ok(Computation::Component(client.clone()))
            }
        }
    }
}

pub(crate) struct Connected {
    client: UnaryProcessClient<Aggregate>,
    binding_sha256: [u8; 32],
}

pub(crate) enum Computation {
    Builtin(Implementation),
    Component(Arc<Connected>),
}

impl From<Implementation> for Computation {
    fn from(value: Implementation) -> Self {
        Self::Builtin(value)
    }
}

impl Computation {
    pub(super) fn identity(&self) -> AggregateImplementation {
        match self {
            Self::Builtin(Implementation::Fold) => AggregateImplementation::Fold,
            Self::Builtin(Implementation::Sorted) => AggregateImplementation::Sorted,
            Self::Component(worker) => AggregateImplementation::Component {
                binding_sha256: worker.binding_sha256,
            },
        }
    }

    pub(super) async fn invoke(
        &self,
        batch: AggregateBatch,
        scope: &ExecutionScope,
        root: &Path,
    ) -> Result<AggregateResult> {
        match self {
            Self::Builtin(implementation) => {
                provider::invoke(*implementation, batch, scope, root).await
            }
            Self::Component(worker) => {
                let count = batch.values.len() as u32;
                let result = worker.client.call(batch, scope).await?;
                ensure!(
                    result.count == count,
                    "aggregate result count differs from admitted input"
                );
                Ok(result)
            }
        }
    }
}
