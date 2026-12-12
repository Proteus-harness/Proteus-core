//! Closed two-fact execution projection for the first independent program.
//!
//! This does not admit an execution, dispatch a provider, or supply a
//! write capability. The owning storage adapter must authenticate the
//! contiguous prefix for the exact binding before returning its projection.

use anyhow::{Result, ensure};
use proteus_kernel_contracts::ids::ExecutionId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    AggregateCandidate, LogId, ReadAccepted, RecordId, RecordStoreFormat, RecordStoreInit,
    RecordStoreMode, RecordStoreReceipt,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionLogVersion {
    #[serde(rename = "ExecutionLog/v1")]
    V1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggregateImplementation {
    Fold,
    Sorted,
    /// The admitted component and its configuration, without provider secrets.
    Component {
        binding_sha256: [u8; 32],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLogBinding {
    pub log_id: LogId,
    pub execution_id: ExecutionId,
    pub generation: Uuid,
    pub admission: ExpectedRowIdentity,
    pub completion: ExpectedRowIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedRowIdentity {
    pub record_id: RecordId,
    pub operation_id: RecordId,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLogInit {
    pub scope: Uuid,
    pub format: RecordStoreFormat,
    pub binding: ExecutionLogBinding,
    pub mode: RecordStoreMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<ExecutionRow<AggregateExecutionFact>>,
}

impl ExecutionLogInit {
    pub fn store_init(&self) -> RecordStoreInit {
        RecordStoreInit {
            scope: self.scope,
            log_id: self.binding.log_id,
            incarnation: self.binding.generation,
            format: self.format,
            mode: self.mode,
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.store_init().validate().map_err(anyhow::Error::msg)?;
        ensure!(
            self.format.is_execution_log(),
            "not an ExecutionLog/v1 format"
        );
        let mut fold = ExecutionLogFold::new(self.binding)?;
        match (self.mode, &self.admission) {
            (RecordStoreMode::CreateNew, Some(row)) => {
                let bytes = row.encode()?;
                fold.push(
                    1,
                    self.binding.admission.operation_id,
                    ExecutionRow::decode(&bytes)?,
                )?;
                ensure!(
                    fold.finish(1)? == ExecutionProjection::Admitted,
                    "missing admission"
                );
            }
            (RecordStoreMode::OpenExisting, None) => {}
            _ => anyhow::bail!("invalid ExecutionLog/v1 admission for binding mode"),
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLogAppend {
    pub expected_sequence: u64,
    pub row: ExecutionRow<AggregateExecutionFact>,
}

/// Trusted host-only status lookup. Unbound reads preserve the original wire.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLogReadRequest {
    pub operation_id: RecordId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_input_sha256: Option<String>,
}

impl ExecutionLogReadRequest {
    pub fn validate(&self) -> Result<()> {
        ReadAccepted {
            operation_id: self.operation_id,
        }
        .validate()
        .map_err(anyhow::Error::msg)?;
        ensure!(
            self.expected_input_sha256
                .as_deref()
                .is_none_or(is_canonical_input_sha256),
            "invalid expected aggregate input digest"
        );
        Ok(())
    }
}

fn is_canonical_input_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionLogRead {
    /// Returned only after authenticating the entire log and the exact head.
    InputConflict {},
    Unconfirmed {},
    VerifiedAccepted {
        receipt: RecordStoreReceipt,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionRow<Fact> {
    pub schema: ExecutionLogVersion,
    pub log_id: LogId,
    pub execution_id: ExecutionId,
    pub generation: Uuid,
    pub record_id: RecordId,
    pub operation_id: RecordId,
    pub sequence: u64,
    pub fact: Fact,
}

const MAX_ENVELOPE_BYTES: usize = 1024;

impl<Fact: Serialize + serde::de::DeserializeOwned> ExecutionRow<Fact> {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() <= MAX_ENVELOPE_BYTES,
            "execution log envelope too large"
        );
        Ok(bytes)
    }

    /// Only the selected codec interprets fact contents. The storage engine
    /// can persist the resulting bytes without depending on domain types.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_ENVELOPE_BYTES,
            "execution log envelope too large"
        );
        let row: Self = serde_json::from_slice(bytes)?;
        ensure!(
            row.encode()? == bytes,
            "noncanonical execution log envelope"
        );
        Ok(row)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AggregateExecutionFact {
    Admitted {
        implementation: AggregateImplementation,
        completion: ExpectedRowIdentity,
        input_sha256: String,
        count: u32,
    },
    ResultAccepted {
        admission_record: RecordId,
        candidate: AggregateCandidate,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExecutionProjection {
    InputConflict,
    Empty,
    Admitted,
    Accepted(RecordStoreReceipt),
}

impl ExecutionProjection {
    /// Transport classification after both physical and logical verification.
    pub fn into_read(self) -> Result<ExecutionLogRead> {
        match self {
            Self::Empty => anyhow::bail!("ExecutionLog admission not confirmed"),
            Self::Admitted => Ok(ExecutionLogRead::Unconfirmed {}),
            Self::Accepted(receipt) => Ok(ExecutionLogRead::VerifiedAccepted { receipt }),
            Self::InputConflict => Ok(ExecutionLogRead::InputConflict {}),
        }
    }
}

pub struct ExecutionLogFold {
    binding: ExecutionLogBinding,
    state: State,
}

enum State {
    Invalid,
    Empty,
    Admitted { count: u32, input_sha256: String },
    Accepted(RecordStoreReceipt),
}

impl ExecutionLogFold {
    pub fn new(binding: ExecutionLogBinding) -> Result<Self> {
        ensure!(
            !binding.log_id.into_uuid().is_nil()
                && !binding.execution_id.into_uuid().is_nil()
                && !binding.generation.is_nil(),
            "missing execution log binding identity"
        );
        let keys = [
            binding.admission.record_id,
            binding.admission.operation_id,
            binding.completion.record_id,
            binding.completion.operation_id,
        ];
        ensure!(
            keys.iter()
                .enumerate()
                .all(|(i, key)| !key.is_nil() && !keys[..i].contains(key)),
            "execution log record and operation identities must be distinct"
        );
        Ok(Self {
            binding,
            state: State::Empty,
        })
    }

    /// The physical adapter checks its bound generation and yields only rows
    /// from one snapshot. Never fold across independently opened snapshots.
    pub fn push(
        &mut self,
        physical_sequence: u64,
        physical_operation: RecordId,
        row: ExecutionRow<AggregateExecutionFact>,
    ) -> Result<()> {
        let result = self.push_checked(physical_sequence, physical_operation, row);
        if result.is_err() {
            self.state = State::Invalid;
        }
        result
    }

    fn push_checked(
        &mut self,
        physical_sequence: u64,
        physical_operation: RecordId,
        row: ExecutionRow<AggregateExecutionFact>,
    ) -> Result<()> {
        ensure!(
            row.log_id == self.binding.log_id
                && row.execution_id == self.binding.execution_id
                && row.generation == self.binding.generation
                && row.sequence == physical_sequence
                && row.operation_id == physical_operation,
            "execution log attribution or physical row identity mismatch"
        );
        let expected = match row.sequence {
            1 => self.binding.admission,
            2 => self.binding.completion,
            _ => anyhow::bail!("invalid execution log transition"),
        };
        ensure!(
            row.record_id == expected.record_id && row.operation_id == expected.operation_id,
            "execution log record identity does not match the admitted binding"
        );
        self.state = match (&self.state, row.sequence, row.fact) {
            (
                State::Empty,
                1,
                AggregateExecutionFact::Admitted {
                    input_sha256,
                    count,
                    completion,
                    ..
                },
            ) => {
                ensure!(
                    completion == self.binding.completion
                        && (1..=64).contains(&count)
                        && is_canonical_input_sha256(&input_sha256),
                    "invalid aggregate admission evidence"
                );
                State::Admitted {
                    input_sha256,
                    count,
                }
            }
            (
                State::Admitted {
                    count,
                    input_sha256,
                },
                2,
                AggregateExecutionFact::ResultAccepted {
                    admission_record,
                    candidate,
                },
            ) => {
                candidate.validate().map_err(anyhow::Error::msg)?;
                ensure!(
                    admission_record == self.binding.admission.record_id
                        && candidate.result.count == *count
                        && candidate.input_sha256 == *input_sha256,
                    "aggregate result does not match the admitted execution"
                );
                State::Accepted(RecordStoreReceipt {
                    operation_id: row.operation_id,
                    sequence: row.sequence,
                    accepted: candidate,
                })
            }
            _ => anyhow::bail!("invalid execution log transition"),
        };
        Ok(())
    }

    /// Call only at authenticated EOF. An admission by itself proves neither
    /// provider dispatch nor a settled result; it never permits replay.
    pub fn finish(self, authenticated_head: u64) -> Result<ExecutionProjection> {
        self.finish_matching(authenticated_head, None)
    }

    /// As with `finish`, the caller must authenticate the complete physical
    /// snapshot first. Compare only in a valid terminal fold state at its exact
    /// head; corrupt or incomplete logs are not evidence of an input conflict.
    pub fn finish_matching(
        self,
        authenticated_head: u64,
        expected_input_sha256: Option<&str>,
    ) -> Result<ExecutionProjection> {
        let conflicts =
            |stored: &str| expected_input_sha256.is_some_and(|expected| expected != stored);
        match (self.state, authenticated_head) {
            (State::Empty, 0) => Ok(ExecutionProjection::Empty),
            (State::Admitted { input_sha256, .. }, 1) if conflicts(&input_sha256) => {
                Ok(ExecutionProjection::InputConflict)
            }
            (State::Admitted { .. }, 1) => Ok(ExecutionProjection::Admitted),
            (State::Accepted(receipt), 2) if conflicts(&receipt.accepted.input_sha256) => {
                Ok(ExecutionProjection::InputConflict)
            }
            (State::Accepted(receipt), 2) => Ok(ExecutionProjection::Accepted(receipt)),
            _ => anyhow::bail!("incomplete execution log snapshot"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_store::AggregateResult;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn binding() -> ExecutionLogBinding {
        ExecutionLogBinding {
            log_id: LogId::from_uuid(id(1)),
            execution_id: ExecutionId::from_uuid(id(2)),
            generation: id(3),
            admission: ExpectedRowIdentity {
                record_id: id(4),
                operation_id: id(5),
            },
            completion: ExpectedRowIdentity {
                record_id: id(6),
                operation_id: id(7),
            },
        }
    }

    fn admitted() -> ExecutionRow<AggregateExecutionFact> {
        ExecutionRow {
            schema: ExecutionLogVersion::V1,
            log_id: binding().log_id,
            execution_id: binding().execution_id,
            generation: binding().generation,
            sequence: 1,
            record_id: id(4),
            operation_id: id(5),
            fact: AggregateExecutionFact::Admitted {
                input_sha256: "1".repeat(64),
                count: 2,
                implementation: AggregateImplementation::Fold,
                completion: binding().completion,
            },
        }
    }

    fn accepted() -> ExecutionRow<AggregateExecutionFact> {
        ExecutionRow {
            schema: ExecutionLogVersion::V1,
            log_id: binding().log_id,
            execution_id: binding().execution_id,
            generation: binding().generation,
            sequence: 2,
            record_id: id(6),
            operation_id: id(7),
            fact: AggregateExecutionFact::ResultAccepted {
                admission_record: id(4),
                candidate: AggregateCandidate {
                    schema_version: 1,
                    contract: "aggregate/v1".into(),
                    input_sha256: "1".repeat(64),
                    result: AggregateResult {
                        count: 2,
                        sum: 8,
                        min: 3,
                        max: 5,
                    },
                },
            },
        }
    }

    fn head1() -> Result<ExecutionLogFold> {
        let mut fold = ExecutionLogFold::new(binding())?;
        fold.push(1, id(5), admitted())?;
        Ok(fold)
    }

    #[test]
    fn admitted_is_not_a_result_and_authenticated_prefix_is_required() -> Result<()> {
        assert_eq!(head1()?.finish(1)?, ExecutionProjection::Admitted);
        assert!(head1()?.finish(2).is_err());
        assert_eq!(
            ExecutionLogFold::new(binding())?.finish(0)?,
            ExecutionProjection::Empty
        );
        Ok(())
    }

    #[test]
    fn unbound_read_keeps_legacy_wire_and_bound_read_checks_digest_shape() -> Result<()> {
        let old = ReadAccepted {
            operation_id: id(7),
        };
        let old_wire = serde_json::to_vec(&old)?;
        let mut request: ExecutionLogReadRequest = serde_json::from_slice(&old_wire)?;
        request.validate()?;
        assert!(request.expected_input_sha256.is_none());
        assert_eq!(serde_json::to_vec(&request)?, old_wire);

        request.expected_input_sha256 = Some("a".repeat(64));
        request.validate()?;
        let bound_wire = serde_json::to_vec(&request)?;
        assert!(serde_json::from_slice::<ReadAccepted>(&bound_wire).is_err());
        for invalid in ["", &"a".repeat(63), &"A".repeat(64), &"z".repeat(64)] {
            request.expected_input_sha256 = Some(invalid.to_owned());
            assert!(request.validate().is_err());
        }
        request.operation_id = Uuid::nil();
        request.expected_input_sha256 = None;
        assert!(request.validate().is_err());
        Ok(())
    }

    #[test]
    fn input_conflict_requires_verified_complete_admission_or_result() -> Result<()> {
        let same = "1".repeat(64);
        let changed = "2".repeat(64);
        assert_eq!(
            head1()?.finish_matching(1, Some(&same))?,
            ExecutionProjection::Admitted
        );
        assert_eq!(
            head1()?.finish_matching(1, Some(&changed))?.into_read()?,
            ExecutionLogRead::InputConflict {}
        );
        let head2 = || -> Result<ExecutionLogFold> {
            let mut fold = head1()?;
            fold.push(2, id(7), accepted())?;
            Ok(fold)
        };
        assert_eq!(
            head2()?.finish_matching(2, Some(&same))?,
            head2()?.finish(2)?
        );
        assert_eq!(
            head2()?.finish_matching(2, Some(&changed))?.into_read()?,
            ExecutionLogRead::InputConflict {}
        );
        let mut invalid = head1()?;
        assert!(invalid.push(2, id(8), accepted()).is_err());
        for (fold, head) in [(head1()?, 2), (head2()?, 1), (invalid, 1)] {
            assert_eq!(
                fold.finish_matching(head, Some(&changed))
                    .unwrap_err()
                    .to_string(),
                "incomplete execution log snapshot"
            );
        }
        Ok(())
    }

    #[test]
    fn only_bound_ordered_facts_yield_result_once() -> Result<()> {
        let mut fold = head1()?;
        fold.push(2, id(7), accepted())?;
        assert!(
            matches!(fold.finish(2)?, ExecutionProjection::Accepted(receipt) if receipt.sequence == 2)
        );
        let mut extra = head1()?;
        extra.push(2, id(7), accepted())?;
        assert!(extra.push(3, id(7), accepted()).is_err());
        assert!(extra.finish(2).is_err());
        let mut no_admission = ExecutionLogFold::new(binding())?;
        assert!(no_admission.push(2, id(7), accepted()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_wrong_binding_identity_and_input() -> Result<()> {
        let mut fold = head1()?;
        assert!(fold.push(2, id(8), accepted()).is_err());
        assert!(fold.push(2, id(7), accepted()).is_err());
        assert!(fold.finish(1).is_err());
        let mut forged = accepted();
        forged.operation_id = id(8);
        assert!(head1()?.push(2, id(8), forged).is_err());
        let mut foreign = accepted();
        foreign.execution_id = ExecutionId::from_uuid(id(8));
        assert!(head1()?.push(2, id(7), foreign).is_err());
        let mut replaced = accepted();
        replaced.generation = id(8);
        assert!(head1()?.push(2, id(7), replaced).is_err());
        let mut wrong_input = accepted();
        if let AggregateExecutionFact::ResultAccepted { candidate, .. } = &mut wrong_input.fact {
            candidate.input_sha256 = "2".repeat(64);
        }
        assert!(head1()?.push(2, id(7), wrong_input).is_err());
        Ok(())
    }

    #[test]
    fn rejects_unknown_version_or_required_fact() -> Result<()> {
        let bytes = serde_json::to_string(&admitted())?;
        assert!(
            serde_json::from_str::<ExecutionRow<AggregateExecutionFact>>(
                &bytes.replace("ExecutionLog/v1", "ExecutionLog/v2")
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ExecutionRow<AggregateExecutionFact>>(
                &bytes.replace("admitted", "unknown")
            )
            .is_err()
        );
        assert_eq!(
            serde_json::from_str::<ExecutionRow<AggregateExecutionFact>>(&bytes)?,
            admitted()
        );
        Ok(())
    }
    #[test]
    fn envelope_is_bounded_and_rejects_noncanonical_rows() -> Result<()> {
        let bytes = accepted().encode()?;
        type Row = ExecutionRow<AggregateExecutionFact>;
        assert_eq!(Row::decode(&bytes)?, accepted());
        assert!(Row::decode(&[b' '; MAX_ENVELOPE_BYTES + 1]).is_err());
        let mut padded = vec![b' '];
        padded.extend(bytes);
        assert!(Row::decode(&padded).is_err());
        Ok(())
    }
}
