//! HTTP contract for durable typed work outside a chat.
mod reports;
pub use reports::*;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{domain::ExecutionId, record_store::AggregateResult};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitAggregateExecution {
    pub submission_id: Uuid,
    pub values: Vec<i32>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionResult {
    Pending {
        execution_id: ExecutionId,
    },
    Completed {
        execution_id: ExecutionId,
        result: AggregateResult,
    },
}
