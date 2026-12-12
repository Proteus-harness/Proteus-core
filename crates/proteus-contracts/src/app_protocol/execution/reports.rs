//! Ordered, immutable reports over already completed application executions.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    contracts::domain_observer::{ObservationDeclaration, ObservationPayload},
    domain::ExecutionId,
    record_store::AggregateResult,
};

pub const MAX_REPORT_ROWS: usize = 64;
pub const EXECUTION_REPORT_FORMAT: &str = "proteus.execution-report/v1";

/// SHA-256 is computed over the compact serde_json encoding of this value.
/// Domain separation covers the format, identity and ordered source rows.
pub fn report_checksum_input(id: Uuid, rows: &[ExecutionReportRow]) -> impl Serialize + '_ {
    (EXECUTION_REPORT_FORMAT, id, rows)
}

/// The client allocates the ID before sending. No input path is accepted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateExecutionReport {
    pub report_id: Uuid,
    pub execution_ids: Vec<ExecutionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReportRow {
    pub execution_id: ExecutionId,
    pub result: AggregateResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReport {
    pub report_id: Uuid,
    pub rows: Vec<ExecutionReportRow>,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionReportFailure {
    NotFound,
    Pending,
    Unavailable,
    Conflict,
}

/// Each row is provisional until the single terminal update is received.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionReportUpdate {
    Row {
        row: ExecutionReportRow,
    },
    Completed {
        report_id: Uuid,
        count: u32,
        sha256: String,
    },
    Failed {
        code: ExecutionReportFailure,
    },
}

/// The observation has neither report contents nor filesystem paths.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReportPublished {
    pub report_id: Uuid,
    pub count: u32,
}

impl ObservationPayload for ExecutionReportPublished {
    const OWNER: &'static str = "execution_report";
    const NAME: &'static str = "published";
    const VERSION: u16 = 1;
}

pub fn report_observations() -> [ObservationDeclaration; 1] {
    [ObservationDeclaration::of::<ExecutionReportPublished>()]
}
