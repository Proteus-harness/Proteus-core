//! Session handles over the selected storage service. No physical journal codec.
use crate::digest_hex::sha256 as sha256_bytes;
use anyhow::{Result, anyhow, bail, ensure};
use proteus_contracts::{
    contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
        StorageHistoryPoint, StorageSessionDescriptor, StorageSnapshot,
    },
    domain::{HistoryCompactionReport, SessionId, ThreadId, TurnId},
    model_standard::CanonicalMessage,
    storage::journal::JournalRecord,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) mod catalog;
mod plain_history;
pub(crate) mod prepared;
pub(crate) mod snapshot;
pub(crate) mod view;
mod writer;
use writer::SessionHandles;

pub type StorageService = Arc<dyn SessionStorage>;

#[derive(Clone)]
pub struct RemoteSessionStore {
    pub(crate) service: StorageService,
    pub(crate) descriptor: StorageSessionDescriptor,
    handles: Arc<SessionHandles>,
    created_root: Option<PathBuf>,
}

impl std::fmt::Debug for RemoteSessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("session", &self.descriptor)
            .finish_non_exhaustive()
    }
}

impl RemoteSessionStore {
    pub fn new(
        service: StorageService,
        config_root: &Path,
        cwd: &Path,
        session_id: SessionId,
    ) -> Result<Self> {
        Self::new_with_parent(service, config_root, cwd, session_id, None)
    }

    pub fn new_with_parent(
        service: StorageService,
        config_root: &Path,
        cwd: &Path,
        session_id: SessionId,
        parent_session_id: Option<SessionId>,
    ) -> Result<Self> {
        ensure!(
            parent_session_id != Some(session_id),
            "session cannot be its own parent"
        );
        let root = crate::core::canonicalize_session_dir_path(config_root.to_owned())?;
        let response = service.execute_blocking(Request::Create {
            config_root: root.clone(),
            workspace_path: std::fs::canonicalize(cwd)?,
            session_id,
            parent_session_id,
        })?;
        let mut store = Self::from_descriptor(service, Self::session_descriptor(response)?);
        store.created_root = Some(root);
        Ok(store)
    }

    pub fn open(service: StorageService, path: PathBuf) -> Result<Self> {
        let descriptor = Self::open_descriptor(&service, path)?;
        Ok(Self::from_descriptor(service, descriptor))
    }

    /// Locate a saved session without joining its live writer/publication state.
    pub(crate) fn location(service: StorageService, path: PathBuf) -> Result<(SessionId, PathBuf)> {
        let descriptor = Self::open_descriptor(&service, path)?;
        Ok((descriptor.session.session_id, descriptor.workspace_path))
    }

    fn open_descriptor(
        service: &StorageService,
        path: PathBuf,
    ) -> Result<StorageSessionDescriptor> {
        Self::session_descriptor(service.execute_blocking(Request::Open { path })?)
    }

    fn session_descriptor(response: Response) -> Result<StorageSessionDescriptor> {
        let Response::Session { descriptor } = response else {
            bail!("storage returned an unexpected session response")
        };
        ensure!(
            descriptor.local_path.is_some(),
            "this client requires a session display locator"
        );
        Ok(descriptor)
    }

    fn from_descriptor(service: StorageService, descriptor: StorageSessionDescriptor) -> Self {
        Self {
            handles: writer::shared_handles(&service, &descriptor.session),
            service,
            descriptor,
            created_root: None,
        }
    }

    pub fn session_dir(&self) -> &Path {
        self.descriptor
            .local_path
            .as_deref()
            .expect("validated display locator")
    }
    pub fn session_id(&self) -> SessionId {
        self.descriptor.session.session_id
    }
    pub fn parent_session_id(&self) -> Option<SessionId> {
        self.descriptor.parent_session_id
    }
    /// Last storage update known to this handle, from its open/create descriptor.
    /// Reading the fallback session list row must not invent a new update time.
    pub(crate) fn descriptor_updated_at_ms(&self) -> Option<u64> {
        u64::try_from(self.descriptor.updated_at_ms).ok()
    }

    pub fn workspace_path(&self) -> Result<PathBuf> {
        Ok(self.descriptor.workspace_path.clone())
    }
    /// Advisory location retained in diagnostics. Reads always use the service.
    pub fn journal_path(&self) -> PathBuf {
        self.descriptor
            .record_location
            .clone()
            .unwrap_or_else(|| self.session_dir().to_owned())
    }

    pub fn storage_service(&self) -> StorageService {
        self.service.clone()
    }

    /// A failed, stale or unsupported inspection is never a negative answer
    /// about an attachment. No caller receives a path or deletion capability.
    pub async fn attachment_retention(&self) -> crate::contracts::AttachmentRetention {
        use crate::contracts::{AttachmentRetention, RetentionHold};
        let hold = |reason| AttachmentRetention::RetainAll { reason };
        if !self.service.supports_attachment_retention() {
            return hold(RetentionHold::Unsupported);
        }
        let request = Request::InspectAttachmentRetention {
            session: self.descriptor.session.clone(),
        };
        match self.service.execute_borrowed(&request).await {
            Ok(Response::AttachmentRetention { report })
                if report.validate_for(&self.descriptor.session).is_ok() =>
            {
                report
            }
            Ok(_) => hold(RetentionHold::Unverified),
            Err(_) => hold(RetentionHold::Unavailable),
        }
    }

    pub fn journal_snapshot(&self) -> Result<proteus_contracts::contracts::StorageSnapshot> {
        Ok(self.snapshot()?.descriptor().clone())
    }

    pub fn read_history_at(
        &self,
        point: StorageHistoryPoint,
    ) -> Result<proteus_contracts::contracts::StorageConversation> {
        self.snapshot()?.conversation(point)
    }

    pub async fn usage_snapshot(&self) -> Result<proteus_contracts::domain::SessionUsageSnapshot> {
        self.clone().project_usage(|usage| usage.into_owned()).await
    }

    pub(crate) fn read_blob_by_hash(&self, sha256: String, max_bytes: u64) -> Result<Vec<u8>> {
        use base64::Engine as _;
        match self.request(Request::ReadBlobByHash {
            session: self.descriptor.session.clone(),
            sha256,
            max_bytes,
        })? {
            Response::BlobData { blob, data_base64 } => {
                let bytes = base64::engine::general_purpose::STANDARD.decode(data_base64)?;
                ensure!(
                    u64::try_from(bytes.len())? == blob.bytes && blob.bytes <= max_bytes,
                    "storage returned an invalid blob length"
                );
                ensure!(
                    blob.sha256 == sha256_bytes(&bytes),
                    "storage returned a different blob"
                );
                Ok(bytes)
            }
            _ => bail!("storage returned an unexpected blob response"),
        }
    }

    /// Decode the display-only response against the selected storage handle.
    /// A caller still decides whether a failed read is fatal or a cache miss.
    pub(super) fn read_display_tail(
        &self,
        source: Option<StorageSnapshot>,
    ) -> Result<(Vec<JournalRecord>, bool)> {
        let request = Request::ReadDisplayTail {
            session: self.descriptor.session.clone(),
            source,
        };
        let response = self.request(request.clone())?;
        request.validate_response(&response)?;
        match response {
            Response::DisplayTail {
                records,
                source_matches,
            } => Ok((records, source_matches)),
            _ => bail!("storage returned an unexpected display tail response"),
        }
    }

    pub(crate) fn request(&self, request: Request) -> Result<Response> {
        self.service.execute_blocking(request)
    }
    pub(crate) fn snapshot(&self) -> Result<snapshot::RemoteJournalSnapshot> {
        snapshot::RemoteJournalSnapshot::open(self.clone())
    }

    pub fn conversation_snapshot(
        &self,
    ) -> Result<proteus_contracts::contracts::ConversationSnapshot> {
        let snapshot = self.snapshot()?;
        let conversation = snapshot.conversation(StorageHistoryPoint::Current)?;
        Ok(proteus_contracts::contracts::ConversationSnapshot {
            revision: conversation.revision.history_revision,
            messages: conversation.messages,
            model_context: conversation.model_context,
        })
    }

    pub fn load_messages(&self) -> Result<Vec<CanonicalMessage>> {
        Ok(self.conversation_snapshot()?.messages)
    }
    fn snapshot_records(&self) -> Result<(snapshot::RemoteJournalSnapshot, Vec<JournalRecord>)> {
        let mut snapshot = self.snapshot()?;
        let mut records = Vec::new();
        snapshot.scan(|record| {
            records.push(record);
            Ok(())
        })?;
        Ok((snapshot, records))
    }

    pub fn load_records(&self) -> Result<Vec<JournalRecord>> {
        Ok(self.snapshot_records()?.1)
    }

    pub(crate) fn load_validated_records(&self) -> Result<Vec<JournalRecord>> {
        // All canonical pages are owned; the worker no longer needs a pinned reader.
        let records = self.load_records()?;
        proteus_session_semantics::JournalValidationState::validate_records(
            self.session_id(),
            &records,
        )?;
        Ok(records)
    }

    /// Project only owned rows the caller needs while keeping the same
    /// strict, sequenced validation as load_validated_records.
    pub(crate) fn visit_validated_records(
        &self,
        mut consume: impl FnMut(JournalRecord),
    ) -> Result<()> {
        let mut snapshot = self.snapshot()?;
        let mut validation = proteus_session_semantics::JournalValidationState::default();
        let mut expected_seq = 1;
        snapshot.scan(|record| {
            validation.apply_sequenced(self.session_id(), &record, &mut expected_seq)?;
            consume(record);
            Ok(())
        })
    }

    pub fn load_projection(&self) -> Result<proteus_session_semantics::JournalProjection> {
        Ok(self.load_projection_with_snapshot()?.0)
    }

    pub fn load_projection_with_snapshot(
        &self,
    ) -> Result<(
        proteus_session_semantics::JournalProjection,
        proteus_contracts::contracts::StorageSnapshot,
    )> {
        let (snapshot, records) = self.snapshot_records()?;
        let descriptor = snapshot.descriptor().clone();
        drop(snapshot);
        let projection =
            proteus_session_semantics::JournalProjection::build(self.session_id(), records)?;
        Ok((projection, descriptor))
    }

    pub async fn append_history(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        messages: &[CanonicalMessage],
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        self.mutate_history(
            thread_id,
            turn_id,
            messages.to_vec(),
            (
                proteus_contracts::storage::journal::HistoryMutationKind::Append,
                None,
            ),
            None,
            vec![],
        )
        .await
    }
    pub async fn replace_history(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        messages: &[CanonicalMessage],
        compaction: Option<HistoryCompactionReport>,
    ) -> Result<()> {
        self.mutate_history(
            thread_id,
            turn_id,
            messages.to_vec(),
            (
                proteus_contracts::storage::journal::HistoryMutationKind::Replace,
                None,
            ),
            compaction,
            vec![],
        )
        .await
    }
    pub async fn clear_history(&self, thread_id: ThreadId) -> Result<()> {
        self.replace_history(thread_id, None, &[], None).await
    }

    pub(crate) async fn read_metadata_document(
        &self,
        key: &str,
    ) -> Result<Option<proteus_contracts::contracts::StorageMetadataDocument>> {
        if let Some(document) = self.draft_metadata(key).await {
            return Ok(document);
        }
        let store = self.clone();
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || {
            match store.request(Request::ReadMetadata {
                session: store.descriptor.session.clone(),
                key,
            })? {
                Response::Metadata { document } => Ok(document),
                _ => Err(anyhow!("storage returned an unexpected metadata response")),
            }
        })
        .await?
    }
}
