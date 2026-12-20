//! A read still goes through the storage worker, including lease, turn and
//! snapshot validation. Only the repeated bytes in its reply are optional.
use super::{CanonicalMessage, PROCESS_SESSION_STORAGE_EXECUTE_METHOD, ProcessExportClient};
use crate::contracts::{
    SessionStorageRequest as Request, SessionStorageResponse as Response, StorageHistoryPoint,
};
use anyhow::{Result, ensure};
use proteus_contracts::standard_process_authority::SESSION_STORAGE_HISTORY_MATCH_FEATURE;
use serde::Deserialize;
use serde_json::Value;

pub(super) struct Candidate {
    messages: Vec<CanonicalMessage>,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
enum Receipt {
    HistoryMatch {
        rows: usize,
        sha256: String,
        response: Response,
    },
}

impl Candidate {
    pub(super) fn prepare(
        client: &ProcessExportClient,
        request: &Request,
        local: &[CanonicalMessage],
    ) -> Result<Option<(Value, Self)>> {
        if local.is_empty()
            || !matches!(
                request,
                Request::ReadCommittedTurn { .. }
                    | Request::ReadConversation {
                        point: StorageHistoryPoint::Current,
                        ..
                    }
            )
            || !client.supports_feature(SESSION_STORAGE_HISTORY_MATCH_FEATURE)
        {
            return Ok(None);
        }
        request.validate()?;
        // If a hint cannot be constructed, leave reconciliation to the full read.
        let Ok(candidate) = Self::from_local(local) else {
            return Ok(None);
        };
        let mut params = client.encode(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, request)?;
        params["history_match"] =
            serde_json::json!({"rows":candidate.messages.len(),"sha256":candidate.sha256});
        Ok(Some((params, candidate)))
    }

    fn from_local(local: &[CanonicalMessage]) -> Result<Self> {
        // Never send live (possibly secret) values or restore them into a
        // display projection. Use the same representation as journal replay.
        let messages = proteus_session_semantics::redacted_history(local)?;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        for row in &messages {
            digest.update(&crate::core::history_message_sha256(row)?);
        }
        Ok(Self {
            messages,
            sha256: crate::digest_hex::encode(digest.finish().as_ref()),
        })
    }

    pub(super) fn decode(self, request: &Request, value: Value) -> Result<Response> {
        let response = if value["result"] == "history_match" {
            let Receipt::HistoryMatch {
                rows,
                sha256,
                mut response,
            } = serde_json::from_value(value)?;
            ensure!(
                rows == self.messages.len() && sha256 == self.sha256,
                "storage history receipt differs from the requested history"
            );
            let messages = match (request, &mut response) {
                (Request::ReadCommittedTurn { .. }, Response::CommittedTurn { state }) => {
                    &mut state.messages
                }
                (
                    Request::ReadConversation {
                        point: StorageHistoryPoint::Current,
                        ..
                    },
                    Response::Conversation { conversation },
                ) => &mut conversation.messages,
                _ => anyhow::bail!("storage history receipt for another operation"),
            };
            ensure!(
                messages.is_empty(),
                "storage returned rows with a history receipt"
            );
            *messages = self.messages;
            response
        } else {
            // A miss includes the real rows from that very same read. There is
            // no retry that could observe a different writer revision.
            drop(self);
            serde_json::from_value(value)?
        };
        request.validate_response(&response)?;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::{SessionLocator, StorageCommittedTurn, StorageRevision, StorageWriterLease},
        domain::{new_session_id, new_thread_id, new_turn_id},
        model_standard::MessageRole,
    };
    use serde_json::json;

    fn read() -> Request {
        Request::ReadCommittedTurn {
            lease: StorageWriterLease {
                session: SessionLocator {
                    session_id: new_session_id(),
                    key: "test".into(),
                },
                generation: uuid::Uuid::new_v4(),
                token: uuid::Uuid::new_v4(),
            },
            thread_id: new_thread_id(),
            turn_id: new_turn_id(),
        }
    }

    fn reply(messages: Vec<CanonicalMessage>) -> Response {
        Response::CommittedTurn {
            state: StorageCommittedTurn {
                messages,
                changed_compactions: 1,
                revision: StorageRevision {
                    session_seq: 10,
                    history_revision: 3,
                },
            },
        }
    }

    #[test]
    fn matching_receipt_reuses_only_redacted_content_and_preserves_commit_facts() {
        let local = CanonicalMessage::text(MessageRole::User, "test")
            .with_metadata(json!({"nested":[{"Authorization":"not-for-display"}]}));
        let hint = Candidate::from_local(&[local.clone()]).unwrap();
        let receipt = json!({"result":"history_match", "rows":1, "sha256":hint.sha256, "response":reply(vec![])});
        let redacted = local.with_metadata(json!({"nested":[{"Authorization":"[REDACTED]"}]}));
        assert_eq!(
            hint.decode(&read(), receipt).unwrap(),
            reply(vec![redacted])
        );
    }

    #[test]
    fn malformed_receipts_fail_but_an_ordinary_miss_returns_durable_content() {
        let local = [CanonicalMessage::text(MessageRole::User, "hint")];
        let hint = || Candidate::from_local(&local).unwrap();
        let receipt = json!({"result":"history_match", "rows":1, "sha256":hint().sha256, "response":reply(vec![])});
        for (field, invalid) in [
            ("sha256", json!("0".repeat(64))),
            ("rows", json!(2)),
            ("response", json!(reply(local.to_vec()))),
            ("response", json!(Response::Done)),
            ("extra", json!(true)),
        ] {
            let mut value = receipt.clone();
            value[field] = invalid;
            assert!(hint().decode(&read(), value).is_err());
        }
        let durable = reply(vec![CanonicalMessage::text(
            MessageRole::User,
            "authoritative",
        )]);
        assert_eq!(hint().decode(&read(), json!(&durable)).unwrap(), durable);
    }
}
