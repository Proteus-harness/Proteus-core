//! Only a verified final page publishes a Resume. The in-progress vector and
//! its anonymous backing belong to this call, including across await points.
use super::{
    PROCESS_SESSION_STORAGE_EXECUTE_METHOD, ProcessExportClient, ProcessInvocationError,
    ProcessInvocationFailure, SessionStorageFailure, storage_failure,
};
use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use proteus_contracts::contracts::session_storage::resume_prefix::{LocalPrefix, PrefixReceipt};
use proteus_contracts::{
    contracts::{
        SESSION_STORAGE_MAX_PAGE_RECORDS, SESSION_STORAGE_MAX_RECORD_BYTES,
        SESSION_STORAGE_PAGE_BYTE_BUDGET, SessionStorageRequest as Request,
        SessionStorageResponse as Response, StorageResumeState, StorageWriterLease,
    },
    domain::MessageId,
    model_standard::{CanonicalMessage, HistoryPages},
    standard_process_authority::SESSION_STORAGE_PAGED_RESUME_FEATURE,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

// v1 bounds, matching the history transport's aggregate byte and row limits.
const MAX_BYTES: usize = 512 * 1024 * 1024;
const MAX_ROWS: usize = 262_144;

fn reserve_resume_tail(rows: &mut Vec<CanonicalMessage>, added: usize, total: usize) {
    const NEXT_TURN_ROWS: usize = 32;
    let capacity = rows.capacity();
    let target = (total + NEXT_TURN_ROWS).min(MAX_ROWS);
    // The receipt already bounds this splice. Do not allocate ahead unless
    // appending this very page would grow the array, and never request more
    // than its ordinary geometric growth. Leave modest room for the next turn.
    if capacity >= 1024 && added > capacity - rows.len() && target < capacity.saturating_mul(2) {
        rows.reserve_exact(target - rows.len());
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    lease: StorageWriterLease,
    offset: usize,
    total: usize,
    done: bool,
    #[cfg(unix)]
    prefix: Option<PrefixReceipt>,
}

pub(super) struct Resume<'a> {
    request: &'a Request,
    wire: Value,
    #[cfg(unix)]
    pub(super) candidate: Option<LocalPrefix>,
    remaining: usize,
    total: usize,
    state: Option<Box<StorageResumeState>>,
    pages: HistoryPages,
    starts: Vec<usize>,
    seen: HashSet<MessageId>,
}

impl<'a> Resume<'a> {
    pub(super) fn prepare(
        client: &ProcessExportClient,
        request: &'a Request,
    ) -> Result<Option<Self>> {
        if !matches!(request, Request::Resume { .. })
            || !client.supports_feature(SESSION_STORAGE_PAGED_RESUME_FEATURE)
        {
            return Ok(None);
        }
        request.validate()?;
        let wire = client.encode(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, request)?;
        Ok(Some(Self::new(request, wire)))
    }

    fn new(request: &'a Request, wire: Value) -> Self {
        Self {
            request,
            wire,
            #[cfg(unix)]
            candidate: None,
            remaining: MAX_BYTES,
            total: 0,
            state: None,
            pages: HistoryPages::default(),
            starts: Vec::new(),
            seen: HashSet::new(),
        }
    }

    pub(super) fn params(&self) -> Value {
        let mut params = self.wire.clone();
        let history = self.state.as_ref().map(|state| &state.conversation);
        params["resume_page"] = json!({
            "offset": history.map_or(0, |h| h.messages.len()),
            "revision": history.map(|h| h.revision),
            "remaining_bytes": self.remaining,
        });
        #[cfg(unix)]
        if let Some(prefix) = &self.candidate {
            params["resume_page"]["prefix"] = json!(prefix.receipt());
        }
        params
    }

    fn failure(&self, error: anyhow::Error) -> anyhow::Error {
        let error = storage_failure(error, self.request);
        let lost = error.downcast_ref::<SessionStorageFailure>()
            == Some(&SessionStorageFailure::InvalidWriterLease)
            || matches!(
                error
                    .downcast_ref::<ProcessInvocationError>()
                    .map(ProcessInvocationError::failure),
                Some(ProcessInvocationFailure::ComponentLost(_))
            );
        if self.state.is_some() && lost {
            // RemoteWriter retries a lost lease or component. Once pinned,
            // that would quietly substitute a new read of a different cut.
            anyhow::anyhow!("storage resume interrupted after pinning: {error:#}")
        } else {
            error
        }
    }

    fn check_page(&mut self, value: &mut Value) -> Result<Receipt> {
        let path = if self.state.is_none() {
            "/state/conversation/messages"
        } else {
            "/conversation/messages"
        };
        let count = value
            .pointer(path)
            .and_then(Value::as_array)
            .context("missing resume page messages")?
            .len();
        ensure!(
            count <= SESSION_STORAGE_MAX_PAGE_RECORDS as usize,
            "resume page exceeds row limit"
        );
        let limit = if count == 1 {
            SESSION_STORAGE_MAX_RECORD_BYTES
        } else {
            SESSION_STORAGE_PAGE_BYTE_BUDGET
        };
        let bytes = crate::json_size::bounded_encoded_len(
            value,
            limit.min(self.remaining),
            "resume exceeded byte budget",
        )?;
        let receipt: Receipt = serde_json::from_value(
            value
                .as_object_mut()
                .and_then(|object| object.remove("resume_page"))
                .context("missing resume page receipt")?,
        )?;
        ensure!(
            matches!(self.request, Request::Resume { lease } if *lease == receipt.lease),
            "resume page belongs to another writer lease"
        );
        // The worker has checked the exact candidate against the leased
        // history. Only the first page can confirm a prefix. A miss is an
        // ordinary page zero, not a second invocation or a new boundary.
        #[cfg(unix)]
        let count = if let Some(received) = receipt.prefix {
            ensure!(
                self.state.is_none()
                    && self
                        .candidate
                        .as_ref()
                        .is_some_and(|p| p.receipt() == received),
                "unmatched resume prefix"
            );
            self.remaining = self
                .remaining
                .checked_sub(received.bytes)
                .filter(|&left| left >= bytes)
                .context("resume exceeded total byte budget")?;
            count + received.rows
        } else {
            count
        };
        let offset = self
            .state
            .as_ref()
            .map_or(0, |s| s.conversation.messages.len());
        ensure!(
            receipt.offset == offset
                && receipt.total <= MAX_ROWS
                && (self.state.is_none() || receipt.total == self.total)
                && (count > 0 || receipt.total == 0)
                && offset + count <= receipt.total
                && receipt.done == (offset + count == receipt.total),
            "invalid resume page range or final marker"
        );
        self.remaining -= bytes;
        ensure!(
            receipt.done || self.remaining > 0,
            "resume exhausted total byte budget"
        );
        Ok(receipt)
    }

    pub(super) fn accept(&mut self, reply: Result<Value>) -> Result<Option<Response>> {
        let mut value = reply.map_err(|error| self.failure(error))?;
        let receipt = self.check_page(&mut value)?;
        let reply: Response = serde_json::from_value(value)?;
        #[cfg(unix)]
        let reply = match (self.candidate.take(), receipt.prefix, reply) {
            (Some(local), Some(_), Response::Resumed { mut state }) => {
                let mut rows = local.into_messages();
                reserve_resume_tail(&mut rows, state.conversation.messages.len(), receipt.total);
                rows.append(&mut state.conversation.messages);
                state.conversation.messages = rows;
                Response::Resumed { state }
            }
            (_, _, reply) => reply,
        };
        if self.state.is_none() {
            self.request.validate_response(&reply)?;
        }
        match (&mut self.state, reply) {
            (slot @ None, Response::Resumed { state }) => {
                self.total = receipt.total;
                *slot = Some(Box::new(state));
            }
            (Some(state), Response::Conversation { conversation }) => {
                ensure!(
                    state.conversation.revision == conversation.revision
                        && conversation.model_context.is_empty(),
                    "resume continuation changed revision or metadata"
                );
                reserve_resume_tail(
                    &mut state.conversation.messages,
                    conversation.messages.len(),
                    receipt.total,
                );
                state.conversation.messages.extend(conversation.messages);
            }
            _ => bail!("unexpected resume page response"),
        }
        let state = self.state.as_mut().expect("accepted resume header");
        // Offsets alone do not catch a replay with a rewritten cursor.
        for row in &state.conversation.messages[receipt.offset..] {
            ensure!(self.seen.insert(row.id), "duplicate resume message id");
        }
        if receipt.done {
            // The final page has passed duplicate detection. Release its scratch
            // index before evicting across the whole history.
            self.seen = HashSet::new();
        }
        // evict retains a hot tail per slice. Merge adjacent equal-sized runs
        // of pages like binary carries, then apply one global budget at EOF.
        // Unlike rescanning the prefix per RPC, each row is visited O(log n)
        // times at most, and already cold bodies are never read back.
        self.starts.push(receipt.offset);
        let n = self.starts.len();
        let start = if receipt.done {
            0
        } else {
            self.starts[n & (n - 1)]
        };
        self.pages
            .evict(&mut state.conversation.messages[start..])
            .context("backing storage resume history")?;
        if !receipt.done {
            return Ok(None);
        }
        let response = Response::Resumed {
            state: *self.state.take().expect("complete resume"),
        };
        self.request.validate_response(&response)?;
        Ok(Some(response))
    }
}

#[cfg(test)]
mod tests;
