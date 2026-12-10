//! Closed, private Conversation worker messages for a matched Core + Modules
//! pair. Not a standard slot, public SessionStorage operation, or authority.
//! The admitted carrier owns physical head/owner/generation/lease checks;
//! typed Core owns canonical JSON, redaction, and transcript semantics.

use std::fmt;

use anyhow::{Result, ensure};
use proteus_kernel_contracts::{
    ids::ExecutionId, process_authority::ProcessContractAuthority,
    process_module::ProcessModuleComposition,
};
use serde::{Deserialize, Deserializer, Serialize, de};
use uuid::Uuid;

use super::{LogId, RecordId};
use crate::{contracts::StorageRevision, domain::SessionId};

pub const SLOT: &str = "conversation_store_private";
pub const CONTRACT_VERSION: &str = "v1";
pub const MODULE_ID: &str = "sqlite";
pub const METHOD: &str = "conversation_store_private.request";
pub const WORKER_CONTROL: &str = "conversation-sqlite-v1";

pub const AUTHORITY: ProcessContractAuthority = ProcessContractAuthority {
    slot: SLOT,
    contract_version: CONTRACT_VERSION,
    composition: ProcessModuleComposition::SelectOne,
    module_methods: &[METHOD],
    module_method_features: &[],
    host_methods: &[],
    host_features: &[],
    required_features: &[],
};

/// Decoded UTF-8 byte budget; one body per envelope. JSON escaping takes at
/// most six bytes per input byte, under the default 8 MiB component frame
/// cap. This does not replace the transport frame cap.
pub const MAX_BODY_BYTES: usize = 1 << 20;
pub const MAX_FACTS: u64 = 4_096;
const MAX_COUNTER: u64 = i64::MAX as u64;

/// Opaque UTF-8 text. The typed leaf must check whether it is canonical JSON
/// for the expected schema; this layer never parses or rewrites its contents.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundedBody(String);

impl BoundedBody {
    pub fn new(value: String) -> Result<Self> {
        ensure!(
            !value.is_empty() && value.len() <= MAX_BODY_BYTES,
            "invalid private Conversation body length"
        );
        Ok(Self(value))
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_BODY_BYTES,
            "invalid private Conversation body length"
        );
        let value = String::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("invalid private Conversation body UTF-8"))?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0.into_bytes()
    }
}

impl<'de> Deserialize<'de> for BoundedBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl fmt::Debug for BoundedBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundedBody")
            .field("bytes", &self.0.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Sha256(String);

impl Sha256 {
    pub fn new(value: String) -> Result<Self> {
        ensure!(
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid private Conversation SHA-256"
        );
        Ok(Self(value))
    }

    pub fn of_bytes(value: &[u8]) -> Self {
        use ring::digest::{SHA256, digest};

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut result = String::with_capacity(64);
        for &byte in digest(&SHA256, value).as_ref() {
            result.push(char::from(HEX[usize::from(byte >> 4)]));
            result.push(char::from(HEX[usize::from(byte & 15)]));
        }
        Self(result)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Sha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub scope: Uuid,
    pub log_id: LogId,
    pub session_id: SessionId,
    /// Physical database incarnation; never the caller's broker generation.
    pub incarnation: Uuid,
}

impl Binding {
    pub fn validate(self) -> Result<()> {
        ensure!(
            ![
                self.scope,
                self.log_id.into_uuid(),
                self.session_id,
                self.incarnation
            ]
            .into_iter()
            .any(|id| id.is_nil()),
            "nil private Conversation binding"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptOwner {
    pub opened_id: RecordId,
    pub execution_id: ExecutionId,
    pub terminal_operation_id: RecordId,
}

impl AttemptOwner {
    pub fn validate(self) -> Result<()> {
        let execution = self.execution_id.into_uuid();
        ensure!(
            !self.opened_id.is_nil()
                && !execution.is_nil()
                && !self.terminal_operation_id.is_nil()
                && self.opened_id != execution
                && self.opened_id != self.terminal_operation_id
                && execution != self.terminal_operation_id,
            "invalid private Conversation attempt owner"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    ContinueExisting,
    ObserveExisting,
}

/// Trusted launch message, not an RPC. A controller must bind it to the
/// independently accepted package, source seal and physically observed tip.
/// The worker root is provided by the launcher, never by this payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub binding: Binding,
    pub base_history_revision: u64,
    pub base_seal_sha256: Sha256,
    pub expected_head: ExpectedHead,
    pub mode: LaunchMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExpectedHead {
    SealedBase {},
    Terminal { receipt: TerminalReceipt },
}

impl Launch {
    pub fn validate(&self) -> Result<()> {
        self.binding.validate()?;
        ensure!(
            self.base_history_revision <= MAX_COUNTER,
            "private Conversation base exceeds SQLite integer range"
        );
        if let ExpectedHead::Terminal { receipt } = &self.expected_head {
            receipt.validate()?;
            ensure!(
                receipt
                    .predecessor
                    .history_revision
                    .checked_sub(self.base_history_revision)
                    .is_some_and(|delta| delta <= receipt.predecessor.session_seq),
                "private Conversation head cannot follow its sealed base"
            );
        }
        Ok(())
    }

    pub fn expected_revision(&self) -> StorageRevision {
        match &self.expected_head {
            ExpectedHead::SealedBase {} => StorageRevision {
                session_seq: 0,
                history_revision: self.base_history_revision,
            },
            ExpectedHead::Terminal { receipt } => receipt.current,
        }
    }

    /// Shape/selection check before the worker touches its already-bound
    /// carrier. This does not check that the current physical lease is intact.
    pub fn validate_request(&self, request: &Request) -> Result<()> {
        request.validate()?;
        ensure!(
            request.binding == self.binding,
            "foreign private Conversation binding"
        );
        ensure!(
            self.mode == LaunchMode::ContinueExisting
                || matches!(request.request, Operation::TerminalStatus { .. }),
            "private Conversation observer cannot mutate"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub binding: Binding,
    pub request: Operation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Open {
        owner: AttemptOwner,
        predecessor: StorageRevision,
        body: BoundedBody,
    },
    Fact {
        owner: AttemptOwner,
        fact_id: RecordId,
        prior_count: u64,
        body: BoundedBody,
    },
    Finish {
        owner: AttemptOwner,
        predecessor: StorageRevision,
        fact_count: u64,
        next_history_revision: u64,
        body: BoundedBody,
    },
    TerminalStatus {
        owner: AttemptOwner,
    },
}

impl Operation {
    pub fn owner(&self) -> AttemptOwner {
        match *self {
            Self::Open { owner, .. }
            | Self::Fact { owner, .. }
            | Self::Finish { owner, .. }
            | Self::TerminalStatus { owner } => owner,
        }
    }
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        self.binding.validate()?;
        self.request.owner().validate()?;
        match self.request {
            Operation::Open { predecessor, .. } => validate_predecessor(predecessor)?,
            Operation::Fact {
                fact_id,
                prior_count,
                ..
            } => ensure!(
                !fact_id.is_nil() && prior_count < MAX_FACTS,
                "invalid private Conversation fact identity or count"
            ),
            Operation::Finish {
                predecessor,
                fact_count,
                next_history_revision,
                ..
            } => {
                validate_predecessor(predecessor)?;
                validate_history_step(predecessor.history_revision, next_history_revision)?;
                validate_fact_count(fact_count)?;
            }
            Operation::TerminalStatus { .. } => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalReceipt {
    pub owner: AttemptOwner,
    pub predecessor: StorageRevision,
    pub current: StorageRevision,
    pub record_sha256: Sha256,
    pub body_sha256: Sha256,
}

impl TerminalReceipt {
    pub fn validate(&self) -> Result<()> {
        self.owner.validate()?;
        validate_predecessor(self.predecessor)?;
        ensure!(
            self.current.session_seq == self.predecessor.session_seq + 1,
            "private Conversation terminal sequence is not dense"
        );
        validate_history_step(
            self.predecessor.history_revision,
            self.current.history_revision,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Terminal {
    pub receipt: TerminalReceipt,
    /// Original stored bytes, not an independently reserialized projection.
    pub body: BoundedBody,
}

impl Terminal {
    pub fn validate(&self) -> Result<()> {
        self.receipt.validate()?;
        ensure!(
            Sha256::of_bytes(self.body.as_bytes()) == self.receipt.body_sha256,
            "private Conversation terminal body SHA-256 differs"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub binding: Binding,
    pub response: Outcome,
}

/// No RPC error form here. Invalid binding, unavailable status and I/O
/// faults must not be turned into Absent, Existing, or Unconfirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Opened {
        owner: AttemptOwner,
        predecessor: StorageRevision,
    },
    Existing {
        owner: AttemptOwner,
        predecessor: StorageRevision,
    },
    FactStored {
        owner: AttemptOwner,
        fact_id: RecordId,
        fact_count: u64,
        record_sha256: Sha256,
    },
    Finished {
        terminal: Terminal,
    },
    Absent {
        owner: AttemptOwner,
    },
    Unconfirmed {
        owner: AttemptOwner,
        predecessor: StorageRevision,
        fact_count: u64,
    },
    Committed {
        terminal: Terminal,
    },
}

impl Response {
    /// Correlate escaped transport bytes and typed identity, not just the
    /// variant reported by the worker. For TerminalStatus, the caller still
    /// compares receipt and body to its own expected durable operation.
    pub fn validate_for(&self, request: &Request) -> Result<()> {
        request.validate()?;
        ensure!(
            self.binding == request.binding,
            "foreign private Conversation response binding"
        );
        match (&request.request, &self.response) {
            (
                Operation::Open {
                    owner, predecessor, ..
                },
                Outcome::Opened {
                    owner: echoed,
                    predecessor: previous,
                }
                | Outcome::Existing {
                    owner: echoed,
                    predecessor: previous,
                },
            ) => ensure!(
                owner == echoed && predecessor == previous,
                "private Conversation open ACK differs"
            ),
            (
                Operation::Fact {
                    owner,
                    fact_id,
                    prior_count,
                    ..
                },
                Outcome::FactStored {
                    owner: echoed,
                    fact_id: id,
                    fact_count,
                    ..
                },
            ) => ensure!(
                owner == echoed && fact_id == id && *fact_count == prior_count + 1,
                "private Conversation fact ACK differs"
            ),
            (
                Operation::Finish {
                    owner,
                    predecessor,
                    next_history_revision,
                    body,
                    ..
                },
                Outcome::Finished { terminal },
            ) => {
                terminal.validate()?;
                ensure!(
                    *owner == terminal.receipt.owner
                        && *predecessor == terminal.receipt.predecessor
                        && *next_history_revision == terminal.receipt.current.history_revision
                        && *body == terminal.body,
                    "private Conversation finish ACK differs"
                );
            }
            (Operation::TerminalStatus { owner }, Outcome::Absent { owner: echoed }) => {
                ensure!(owner == echoed, "private Conversation status owner differs");
            }
            (
                Operation::TerminalStatus { owner },
                Outcome::Unconfirmed {
                    owner: echoed,
                    predecessor,
                    fact_count,
                },
            ) => {
                ensure!(owner == echoed, "private Conversation status owner differs");
                validate_predecessor(*predecessor)?;
                validate_fact_count(*fact_count)?;
            }
            (Operation::TerminalStatus { owner }, Outcome::Committed { terminal }) => {
                terminal.validate()?;
                ensure!(
                    *owner == terminal.receipt.owner,
                    "private Conversation status owner differs"
                );
            }
            _ => anyhow::bail!("wrong private Conversation response form"),
        }
        Ok(())
    }
}

fn validate_predecessor(previous: StorageRevision) -> Result<()> {
    ensure!(
        previous.session_seq < MAX_COUNTER && previous.history_revision <= MAX_COUNTER,
        "private Conversation predecessor exceeds SQLite counter range"
    );
    Ok(())
}

fn validate_history_step(previous: u64, current: u64) -> Result<()> {
    ensure!(
        current <= MAX_COUNTER
            && current
                .checked_sub(previous)
                .is_some_and(|delta| delta <= 1),
        "invalid private Conversation history revision step"
    );
    Ok(())
}

fn validate_fact_count(count: u64) -> Result<()> {
    ensure!(
        count <= MAX_FACTS,
        "private Conversation fact count exceeds budget"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
