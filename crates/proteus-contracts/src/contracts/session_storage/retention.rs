//! Positive attachment evidence only. No response authorizes deleting a file.
use super::{SESSION_STORAGE_MAX_BLOB_BYTES, SessionLocator, StorageBlobRef, StorageRevision};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

pub const SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE: &str = "attachment_retention";
pub const MAX_RETENTION_IMAGES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionHold {
    Active,
    Unsupported,
    Unavailable,
    Unverified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentOwner {
    Session,
    Conversation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRoot {
    HistoryRecord,
    CurrentHistory,
    ModelRequest,
    ModelMessage,
    ModelResponse,
    HookTrace,
    UploadReceipt,
    ArchivedCopy,
    Unattributed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedAttachment {
    pub image: StorageBlobRef,
    pub roots: Vec<AttachmentRoot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttachmentRetention {
    RetainAll {
        reason: RetentionHold,
    },
    /// At this revision all images remain protected, including unattributed
    /// data. Other journal objects and metadata are always retained wholesale.
    Inspected {
        session: SessionLocator,
        revision: StorageRevision,
        owner: AttachmentOwner,
        images: Vec<RetainedAttachment>,
    },
}

impl AttachmentRetention {
    pub fn validate_for(&self, expected: &SessionLocator) -> Result<()> {
        let Self::Inspected {
            session,
            revision,
            images,
            ..
        } = self
        else {
            return Ok(());
        };
        ensure!(
            session == expected,
            "attachment evidence belongs to a different session"
        );
        ensure!(
            revision.history_revision <= revision.session_seq,
            "invalid attachment evidence revision"
        );
        ensure!(
            images.len() <= MAX_RETENTION_IMAGES,
            "attachment report exceeds its budget"
        );
        let mut previous: Option<&str> = None;
        for item in images {
            let hash = item.image.sha256.as_str();
            ensure!(
                hash.len() == 64
                    && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    && item.image.bytes <= SESSION_STORAGE_MAX_BLOB_BYTES
                    && previous.is_none_or(|id| id < hash),
                "invalid or unordered attachment evidence"
            );
            ensure!(
                !item.roots.is_empty() && item.roots.windows(2).all(|pair| pair[0] < pair[1]),
                "missing or duplicate attachment roots"
            );
            ensure!(
                (!item.roots.contains(&AttachmentRoot::Unattributed) || item.roots.len() == 1)
                    && (!item.roots.contains(&AttachmentRoot::CurrentHistory)
                        || item.roots.contains(&AttachmentRoot::HistoryRecord)),
                "inconsistent attachment roots"
            );
            previous = Some(hash);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{SessionStorageRequest, SessionStorageResponse};
    use crate::domain::new_session_id;

    #[test]
    fn retention_is_bound_to_the_exact_locator_revision_and_canonical_root_set() {
        let session = SessionLocator {
            session_id: new_session_id(),
            key: "generation-a".into(),
        };
        let request = SessionStorageRequest::InspectAttachmentRetention {
            session: session.clone(),
        };
        let report = AttachmentRetention::Inspected {
            session,
            revision: StorageRevision {
                session_seq: 2,
                history_revision: 1,
            },
            owner: AttachmentOwner::Session,
            images: vec![RetainedAttachment {
                image: StorageBlobRef {
                    sha256: "a".repeat(64),
                    bytes: 10,
                },
                roots: vec![
                    AttachmentRoot::HistoryRecord,
                    AttachmentRoot::CurrentHistory,
                ],
            }],
        };
        let validate = |report| {
            request.validate_response(&SessionStorageResponse::AttachmentRetention { report })
        };
        validate(report.clone()).unwrap();
        validate(AttachmentRetention::RetainAll {
            reason: RetentionHold::Unverified,
        })
        .unwrap();
        for variant in 0..9 {
            let mut invalid = report.clone();
            let AttachmentRetention::Inspected {
                session,
                revision,
                images,
                ..
            } = &mut invalid
            else {
                unreachable!()
            };
            match variant {
                0 => session.key = "generation-b".into(),
                1 => revision.history_revision = 3,
                2 => images[0].image.sha256 = "B".repeat(64),
                3 => images[0].image.bytes = SESSION_STORAGE_MAX_BLOB_BYTES + 1,
                4 => images[0].roots.clear(),
                5 => images[0].roots.push(AttachmentRoot::CurrentHistory),
                6 => images[0].roots.push(AttachmentRoot::Unattributed),
                7 => images.push(images[0].clone()),
                _ => images.resize(MAX_RETENTION_IMAGES + 1, images[0].clone()),
            }
            assert!(validate(invalid).is_err(), "variant {variant}");
        }
    }
}
