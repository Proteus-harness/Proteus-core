//! A report is a read-only consumer of execution receipts. Its producer can
//! read ahead, but only the consumer of the final frame may publish a file.
mod artifact;

use std::{
    collections::HashSet,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use proteus_contracts::app_protocol::execution::{
    CreateExecutionReport, ExecutionReport, ExecutionReportFailure as Failure,
    ExecutionReportPublished, ExecutionReportRow as Row, ExecutionReportUpdate as Update,
    ExecutionResult, MAX_REPORT_ROWS,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use super::{Generation, OperationError, unix::resolve_root};
use crate::{
    domain::ExecutionId,
    resource_fifo::{Fifo, Frame, Sender},
};

const QUEUE_ROWS: usize = 8;
const QUEUE_BYTES: NonZeroU32 = NonZeroU32::new(512).unwrap();
static ACTIVE: Semaphore = Semaphore::const_new(4);

pub(crate) struct ReportStream {
    fifo: Fifo<Row, Result<(), Failure>>,
    cursor: Uuid,
    _permit: Arc<SemaphorePermit<'static>>,
    generation: Arc<Generation>,
    root: PathBuf,
    report_id: Uuid,
    output: Option<Output>,
}

// Only a new report needs a second copy of rows delivered to the client.
enum Output {
    Collect(Vec<Row>),
    Existing { count: u32, sha256: String },
}

fn invalid(message: &str) -> OperationError {
    OperationError::InvalidInput(message.into())
}

fn validate(input: &CreateExecutionReport) -> Result<(), OperationError> {
    if input.report_id.is_nil() || !(1..=MAX_REPORT_ROWS).contains(&input.execution_ids.len()) {
        return Err(invalid(
            "expected a non-nil report ID and 1–64 execution IDs",
        ));
    }
    let mut ids = HashSet::new();
    if !input
        .execution_ids
        .iter()
        .all(|id| !id.into_uuid().is_nil() && ids.insert(*id))
    {
        return Err(invalid("expected distinct non-nil execution IDs"));
    }
    Ok(())
}

pub(crate) fn get(
    generation: Option<Arc<Generation>>,
    config_path: Option<&Path>,
    id: Uuid,
) -> Result<Option<ExecutionReport>, OperationError> {
    let generation = generation.ok_or(OperationError::Disabled)?;
    if id.is_nil() {
        return Err(invalid("report ID must not be nil"));
    }
    let root = resolve_root(&generation.settings, config_path)?;
    Ok(artifact::read(&root, id)?)
}

impl ReportStream {
    pub(crate) fn start(
        generation: Option<Arc<Generation>>,
        config_path: Option<&Path>,
        input: CreateExecutionReport,
    ) -> Result<Self, OperationError> {
        let generation = generation.ok_or(OperationError::Disabled)?;
        validate(&input)?;
        let permit = Arc::new(
            ACTIVE
                .try_acquire()
                .context("execution report limit reached")?,
        );
        let root = resolve_root(&generation.settings, config_path)?;
        let ids = input.execution_ids;
        let (output, replay) = match artifact::read(&root, input.report_id)? {
            Some(ExecutionReport { rows, sha256, .. }) => {
                let stored = rows.iter().map(|row| row.execution_id);
                if !stored.eq(ids.iter().copied()) {
                    return Err(OperationError::Conflict);
                }
                let count = rows.len() as u32;
                (Output::Existing { count, sha256 }, Some(rows.into_iter()))
            }
            None => (Output::Collect(Vec::with_capacity(ids.len())), None),
        };
        let fifo = Fifo::default();
        let cursor = fifo
            .start(QUEUE_ROWS, QUEUE_BYTES, |sender| {
                let generation = generation.clone();
                let config_path = config_path.map(Path::to_owned);
                let permit = permit.clone();
                tokio::spawn(async move {
                    let result = produce(
                        &sender,
                        generation,
                        config_path.as_deref(),
                        ids,
                        replay,
                        permit,
                    )
                    .await;
                    let _ = sender.send(Frame::End(result), 1).await;
                })
            })
            .map_err(|error| anyhow::anyhow!("start report FIFO: {error:?}"))?;
        Ok(Self {
            fifo,
            cursor,
            _permit: permit,
            generation,
            root,
            report_id: input.report_id,
            output: Some(output),
        })
    }

    pub(crate) async fn next(&mut self) -> Option<Update> {
        self.output.as_ref()?;
        let outcome = match self.fifo.next(self.cursor).await {
            Ok(Frame::Item(row)) => {
                if let Some(Output::Collect(rows)) = &mut self.output {
                    rows.push(row.clone());
                }
                return Some(Update::Row { row });
            }
            Ok(Frame::End(outcome)) => outcome,
            Err(_) => Err(Failure::Unavailable),
        };
        Some(match (outcome, self.output.take()?) {
            (Err(code), _) => Update::Failed { code },
            (Ok(()), Output::Existing { count, sha256 }) => Update::Completed {
                report_id: self.report_id,
                count,
                sha256,
            },
            (Ok(()), Output::Collect(rows)) => self.publish(rows).await.unwrap_or_else(|error| {
                eprintln!("execution report unavailable: {error:#}");
                Update::Failed {
                    code: Failure::Unavailable,
                }
            }),
        })
    }

    async fn publish(&mut self, rows: Vec<Row>) -> anyhow::Result<Update> {
        let report_id = self.report_id;
        let count = rows.len() as u32;
        let root = self.root.clone();
        let staged =
            tokio::task::spawn_blocking(move || artifact::Staged::prepare(root, report_id, rows))
                .await??;
        // No await between publication and notification. A detached staging
        // task can only drop its private temporary file, never publish it.
        let expected = staged.report.sha256.clone();
        let (report, published) = staged.publish()?;
        if report.sha256 != expected {
            return Ok(Update::Failed {
                code: Failure::Conflict,
            });
        }
        if published {
            self.generation
                .observers
                .publish(|| ExecutionReportPublished { report_id, count });
        }
        Ok(Update::Completed {
            report_id,
            count,
            sha256: report.sha256,
        })
    }
}

async fn produce(
    sender: &Sender<Row, Result<(), Failure>>,
    generation: Arc<Generation>,
    config_path: Option<&Path>,
    ids: Vec<ExecutionId>,
    mut replay: Option<std::vec::IntoIter<Row>>,
    permit: Arc<SemaphorePermit<'static>>,
) -> Result<(), Failure> {
    for id in ids {
        let row = if let Some(replay) = &mut replay {
            replay.next().ok_or(Failure::Unavailable)?
        } else {
            match super::read(Some(generation.clone()), config_path, id, permit.clone()).await {
                Ok(Some(ExecutionResult::Completed {
                    execution_id,
                    result,
                })) => Row {
                    execution_id,
                    result,
                },
                Ok(Some(ExecutionResult::Pending { .. })) => return Err(Failure::Pending),
                Ok(None) => return Err(Failure::NotFound),
                Err(_) => return Err(Failure::Unavailable),
            }
        };
        let weight = crate::json_size::encoded_len(&row, QUEUE_BYTES.get() as usize)
            .ok_or(Failure::Unavailable)?;
        sender
            .send(Frame::Item(row), weight)
            .await
            .map_err(|_| Failure::Unavailable)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
