//! Compiled host-only acceptance contract; not part of the standard slot catalog.
#[doc(hidden)]
pub mod conversation;
#[doc(hidden)]
pub mod execution_log;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use proteus_kernel_contracts::ids::LogId;
use proteus_kernel_contracts::{
    ids::RecordId, process_authority::ProcessContractAuthority,
    process_module::ProcessModuleComposition,
};

pub const SLOT: &str = "record_store";
pub const MODULE_ID: &str = "sqlite";
pub const JSONL_MODULE_ID: &str = "jsonl";
pub const JSONL_WORKER_CONTROL: &str = "jsonl-v1";
pub const CONTRACT_VERSION: &str = "v1";
pub const APPEND_ACCEPTED: &str = "append_accepted";
pub const ACCEPTED: &str = "accepted";
pub const INTERNAL_WORKER_ENV: &str = "PROTEUS_INTERNAL_RECORD_STORE";

pub const AUTHORITY: ProcessContractAuthority = ProcessContractAuthority {
    slot: SLOT,
    contract_version: CONTRACT_VERSION,
    composition: ProcessModuleComposition::SelectOne,
    module_methods: &[APPEND_ACCEPTED, ACCEPTED],
    module_method_features: &[],
    host_methods: &[],
    host_features: &[],
    required_features: &[],
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordStoreFormat {
    #[serde(rename = "sqlite-aggregate/v1")]
    SqliteAggregateV1,
    #[serde(rename = "jsonl-aggregate/v1")]
    JsonlAggregateV1,
    #[serde(rename = "sqlite-execution-log/v1")]
    SqliteExecutionLogV1,
    #[serde(rename = "jsonl-execution-log/v1")]
    JsonlExecutionLogV1,
}

impl RecordStoreFormat {
    /// A trusted launcher fixes the physical format and the corresponding private export together.
    pub const fn module_id(self) -> &'static str {
        match self {
            Self::SqliteAggregateV1 | Self::SqliteExecutionLogV1 => MODULE_ID,
            Self::JsonlAggregateV1 | Self::JsonlExecutionLogV1 => JSONL_MODULE_ID,
        }
    }

    pub const fn worker_control(self) -> &'static str {
        match self {
            Self::SqliteAggregateV1 => "1",
            Self::JsonlAggregateV1 => JSONL_WORKER_CONTROL,
            Self::SqliteExecutionLogV1 => "sqlite-execution-log-v1",
            Self::JsonlExecutionLogV1 => "jsonl-execution-log-v1",
        }
    }

    pub const fn is_execution_log(self) -> bool {
        matches!(self, Self::SqliteExecutionLogV1 | Self::JsonlExecutionLogV1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordStoreMode {
    CreateNew,
    OpenExisting,
}

/// Ownership is decided once by the trusted launcher. The store root is the
/// approved worker cwd, never carried by a per-operation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordStoreInit {
    pub scope: Uuid,
    pub log_id: LogId,
    pub incarnation: Uuid,
    pub format: RecordStoreFormat,
    pub mode: RecordStoreMode,
}

impl RecordStoreInit {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.scope.is_nil() || self.log_id.into_uuid().is_nil() || self.incarnation.is_nil() {
            return Err("record store init identities must not be nil");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateResult {
    pub count: u32,
    pub sum: i64,
    pub min: i32,
    pub max: i32,
}

/// Candidate from a trusted known Program. It does not imply durable commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateCandidate {
    pub schema_version: u8,
    pub contract: String,
    pub input_sha256: String,
    pub result: AggregateResult,
}

impl AggregateCandidate {
    pub fn validate(&self) -> Result<(), &'static str> {
        let result = &self.result;
        if self.schema_version != 1
            || self.contract != "aggregate/v1"
            || self.input_sha256.len() != 64
            || !self
                .input_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || !(1..=64).contains(&result.count)
            || result.min < -1_000_000
            || result.max > 1_000_000
            || result.min > result.max
        {
            return Err("invalid aggregate candidate");
        }
        let min = i64::from(result.min);
        let max = i64::from(result.max);
        let count = i64::from(result.count);
        let possible = if count == 1 {
            min == max && result.sum == min
        } else {
            let fixed = min + max;
            let remaining = count - 2;
            (fixed + remaining * min..=fixed + remaining * max).contains(&result.sum)
        };
        if !possible {
            return Err("impossible aggregate bounds and sum");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppendAccepted {
    pub operation_id: RecordId,
    pub expected_sequence: u64,
    pub accepted: AggregateCandidate,
}

impl AppendAccepted {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.operation_id.is_nil() || self.expected_sequence >= i64::MAX as u64 {
            return Err("invalid append operation id or sequence");
        }
        self.accepted.validate()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadAccepted {
    pub operation_id: RecordId,
}

impl ReadAccepted {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.operation_id.is_nil() {
            return Err("invalid read operation id");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordStoreReceipt {
    pub operation_id: RecordId,
    pub sequence: u64,
    pub accepted: AggregateCandidate,
}

/// No fault form is encoded here. Errors are RPC errors, never absence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AcceptedRead {
    VerifiedAbsent {},
    VerifiedAccepted { receipt: RecordStoreReceipt },
}
