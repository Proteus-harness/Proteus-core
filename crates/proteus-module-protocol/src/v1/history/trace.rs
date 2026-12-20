//! Host-only accounting. Never keep a Value, a wire id or a caller-provided
//! string in the sample. In particular method names are not trusted log text.
use std::{io::Write, sync::OnceLock};

use serde_json::Value;

use super::{FEATURE, HistoryRef, LEGACY_MAX_BYTES, MIN_BYTES, chunks, path, weight};
use crate::v1::{
    json_size::serialized_payload_len,
    pending::{LoopState, WorkerGeneration},
};

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("PROTEUS_HISTORY_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

fn size(value: &Value) -> usize {
    serialized_payload_len(value).unwrap_or_default()
}

fn method(slot: &str, name: &str) -> Option<&'static str> {
    Some(match (slot, name) {
        ("workflow", "run") => "run",
        ("hook", "hook.invoke") => "hook.invoke",
        ("model", "stream") => "stream",
        ("session_storage", "execute") => "execute",
        ("workflow", "host.context.prepare") => "host.context.prepare",
        ("workflow", "host.model.complete") => "host.model.complete",
        ("workflow", "host.model.stream.start") => "host.model.stream.start",
        ("workflow", "host.history.checkpoint") => "host.history.checkpoint",
        _ => return None,
    })
}

// Match the primary history field only. Byte counts cover the complete logical
// params/result, including other fields such as diagnostics or a hook trace.
fn messages<'a>(name: &str, response: bool, value: &'a Value) -> Option<&'a Value> {
    let ptr = match (name, response) {
        ("host.context.prepare", false) => "/input/messages",
        ("host.context.prepare", true) => "/output/messages",
        ("host.model.complete" | "host.model.stream.start", false) => "/request/messages",
        ("hook.invoke", true) => "/result/messages",
        ("execute", true) => {
            return value
                .pointer("/state/conversation/messages")
                .or_else(|| value.pointer("/state/messages"));
        }
        ("hook.invoke", false) => path("hook", name, value)?,
        ("run", false) => path("workflow", name, value)?,
        ("stream", false) => path("model", name, value)?,
        ("execute", false) => path("session_storage", name, value)?,
        _ => return None,
    };
    value.pointer(ptr)
}

pub(crate) struct Sample {
    method: &'static str,
    response: bool,
    payload: usize,
    wire: usize,
    mode: &'static str,
    fallback: &'static str,
    hit: bool,
}

impl Sample {
    fn new(method: &'static str, response: bool) -> Self {
        Self {
            method,
            response,
            payload: 0,
            wire: 0,
            mode: "plain",
            fallback: "no_field",
            hit: false,
        }
    }

    pub(crate) fn invocation(slot: &str, name: &str, params: &Value) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let mut sample = Self::new(method(slot, name)?, false);
        sample.payload = size(params);
        Some(sample)
    }

    pub(in crate::v1) fn incoming(state: &LoopState, frame: &Value) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let worker = state.worker.as_ref()?;
        let (name, response, body) = if let Some(name) = frame.get("method") {
            // Chunk notifications carry no top-level id. They are accounted
            // for by Receiver's existing budget when the envelope arrives.
            let parent = state
                .pending
                .get(frame.pointer("/params/invocation_id")?.as_str()?)?;
            (
                method(&parent.invocation.target.slot, name.as_str()?)?,
                false,
                frame.pointer("/params/params")?,
            )
        } else {
            let pending = state.pending.get(frame.get("id")?.as_str()?)?;
            (
                method(&pending.invocation.target.slot, &pending.method)?,
                true,
                frame.get("result")?,
            )
        };
        let mut sample = Self::new(name, response);
        sample.wire = size(frame)
            + 1
            + worker
                .chunks
                .as_ref()
                .map_or(0, |t| t.incoming.staged_bytes());
        sample.encoding(worker, body, false);
        Some(sample)
    }

    pub(crate) fn reply(&self, result: &Value) -> Box<Self> {
        let mut reply = Self::new(self.method, true);
        reply.payload = size(result);
        Box::new(reply)
    }

    pub(in crate::v1) fn outgoing(&mut self, worker: &WorkerGeneration, frame: &Value) {
        let body = if self.response {
            frame.get("result")
        } else {
            frame.pointer("/params/params")
        };
        if let Some(body) = body {
            self.encoding(worker, body, true);
        }
    }

    fn encoding(&mut self, worker: &WorkerGeneration, body: &Value, outbound: bool) {
        let Some(rows) = messages(self.method, self.response, body) else {
            return;
        };
        if rows.get("history_ref").is_some()
            || rows.get("history_base").is_some()
            || rows.get("history_seed").is_some()
        {
            self.mode = if rows.get("history_ref").is_some() {
                "ref"
            } else {
                "delta"
            };
            self.hit = rows
                .get("spans")
                .and_then(Value::as_array)
                .is_some_and(|s| !s.is_empty());
            self.fallback = if self.hit { "none" } else { "seed" };
            return;
        }
        // A plain multipart seed is still a placeholder at this point.
        if !rows.is_array() && rows.get("history_chunks").is_none() {
            return;
        }
        let refs = worker.chunks.as_ref().is_some_and(|t| t.scope.is_some());
        self.fallback = if worker
            .manifest
            .metadata
            .0
            .get(FEATURE)
            .and_then(Value::as_bool)
            != Some(true)
        {
            "not_negotiated"
        } else if !outbound {
            // The peer does not send its local reason. Do not infer e.g. a
            // spool error from an ordinary concurrent preparation.
            "peer_plain"
        } else if self.response {
            "plain_reply"
        } else {
            let size = weight(rows);
            if self.method != "run" && size < MIN_BYTES {
                "below_min"
            } else if !refs && size > LEGACY_MAX_BYTES {
                "legacy_limit"
            } else if refs
                && (!rows
                    .as_array()
                    .is_some_and(|items| HistoryRef::eligible(items))
                    || size > 2 * chunks::MAX_BATCH_BYTES)
            {
                "ref_limit"
            } else {
                "base_unavailable"
            }
        };
    }

    pub(crate) fn received(&self, body: &Value) {
        self.emit("in", "decoded", size(body), "na", None);
    }

    pub(crate) fn queued(mut self, bytes: usize, queue: &'static str, usage: (usize, usize)) {
        self.wire = bytes;
        self.emit("out", "queued", self.payload, queue, Some(usage));
    }

    fn emit(
        &self,
        direction: &str,
        stage: &str,
        payload: usize,
        queue: &str,
        usage: Option<(usize, usize)>,
    ) {
        let kind = if self.response { "response" } else { "request" };
        let (used, limit) = usage.unwrap_or_default();
        // Diagnostic output must not turn a closed stderr into an RPC failure.
        let _ = writeln!(
            std::io::stderr().lock(),
            "[proteus-history] method={} direction={direction} kind={kind} stage={stage} payload_bytes={} wire_bytes={} mode={} base_hit={} fallback={} queue={queue} queue_bytes={used} queue_limit_bytes={limit}",
            self.method,
            payload,
            self.wire,
            self.mode,
            u8::from(self.hit),
            self.fallback
        );
    }
}
