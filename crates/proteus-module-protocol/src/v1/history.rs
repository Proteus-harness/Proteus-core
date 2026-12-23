//! Negotiated framing for repeated arrays of messages. Only the transport sees
//! these references. A module still receives exactly the original JSON input.
use anyhow::{Context, Result, ensure};
use proteus_kernel_contracts::process_module::ProcessComponentExportRef;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

pub mod chunks;
mod reference;
mod spool;
#[cfg(feature = "host")]
pub(super) mod trace;
use reference::HistoryRef;
pub use reference::{REF_FEATURE, Scope};

pub const FEATURE: &str = "proteus/history_delta_v1";
const MIN_BYTES: usize = 64 * 1024;
const LEGACY_MAX_BYTES: usize = 32 * 1024 * 1024;

// One base per worker generation. Workflow callbacks pin only their own input,
// even if another invocation has since replaced the worker's current base.
#[derive(Clone)]
pub struct Base {
    id: String,
    export: ProcessComponentExportRef,
    reference: Option<HistoryRef>,
    // Only history_delta_v1 retains a full in-memory snapshot.
    messages: Arc<[Arc<Value>]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delta {
    history_base: String,
    // [destination offset, source offset, length], ordered in both arrays.
    spans: Vec<[usize; 3]>,
    added: Vec<Value>,
}

#[cfg(feature = "host")]
pub(super) fn has_history(slot: &str, method: &str, params: &Value) -> bool {
    path(slot, method, params)
        .and_then(|path| params.pointer(path))
        .is_some()
}

fn path(slot: &str, method: &str, params: &Value) -> Option<&'static str> {
    match (slot, method) {
        ("workflow", "run") => Some("/history"),
        ("model", "stream") => Some("/request/messages"),
        ("session_storage", "execute")
            if params["operation"] == "commit"
                && params.pointer("/commit/entry/kind")?.as_str()? == "hook_invoked"
                && params
                    .pointer("/commit/entry/payload/input/event/event")?
                    .as_str()?
                    == "before_model" =>
        {
            Some("/commit/entry/payload/input/event/request/messages")
        }
        ("hook", "hook.invoke") => match params.pointer("/event/event")?.as_str()? {
            "before_context" => Some("/event/input/messages"),
            "before_model" => Some("/event/request/messages"),
            "turn_started" => Some("/event/history"),
            _ => None,
        },
        _ => None,
    }
}

// Limit retained strings and JSON nodes, including object allocation overhead.
// Both exact accounting and the paging precheck use the same weights.
fn visit_weight(v: &Value, charge: &mut impl FnMut(usize) -> bool) -> bool {
    if !charge(32) {
        return false;
    }
    match v {
        Value::String(s) => charge(s.len()),
        Value::Array(a) => a.iter().all(|v| visit_weight(v, charge)),
        Value::Object(o) => o
            .iter()
            .all(|(k, v)| charge(96 + k.len()) && visit_weight(v, charge)),
        _ => true,
    }
}

fn weight(v: &Value) -> usize {
    let mut total = 0;
    visit_weight(v, &mut |size| {
        total += size;
        true
    });
    total
}

fn weight_below(v: &Value, cap: usize) -> bool {
    let mut remaining = cap;
    visit_weight(v, &mut |size| {
        if size >= remaining {
            return false;
        }
        remaining -= size;
        true
    })
}

fn take_added(value: &mut Value, spans: &[[usize; 3]]) -> Value {
    if spans.is_empty() {
        return value.take();
    }
    let mut items = std::mem::take(value.as_array_mut().unwrap()).into_iter();
    let mut added = Vec::new();
    let mut cursor = 0;
    for &[at, _, n] in spans {
        added.extend(items.by_ref().take(at - cursor));
        items.nth(n - 1);
        cursor = at + n;
    }
    added.extend(items);
    Value::Array(added)
}

impl Base {
    pub fn owns(&self, id: &str) -> bool {
        self.id == id
    }

    fn capture(
        id: &str,
        export: &ProcessComponentExportRef,
        items: &[Value],
        previous: Option<&Self>,
        spans: &[[usize; 3]],
    ) -> Self {
        let messages = if let (Some(base), [[0, 0, count]]) = (previous, spans)
            && *count == items.len()
            && *count == base.messages.len()
        {
            // The established match or decoded delta covers the entire base.
            // The new invocation id is independent of the immutable rows.
            Arc::clone(&base.messages)
        } else {
            // Reuse immutable rows across overlapping callbacks. Only new or
            // changed rows need to be copied into a new cache table.
            let mut rows = Vec::with_capacity(items.len());
            let mut cursor = 0;
            if let Some(base) = previous {
                for &[at, start, n] in spans {
                    rows.extend(items[cursor..at].iter().cloned().map(Arc::new));
                    rows.extend_from_slice(&base.messages[start..start + n]);
                    cursor = at + n;
                }
            }
            rows.extend(items[cursor..].iter().cloned().map(Arc::new));
            rows.into()
        };
        Self {
            id: id.to_owned(),
            export: export.clone(),
            reference: None,
            messages,
        }
    }

    fn from_ref(id: &str, export: &ProcessComponentExportRef, reference: HistoryRef) -> Self {
        Self {
            id: id.to_owned(),
            export: export.clone(),
            reference: Some(reference),
            messages: Arc::default(),
        }
    }

    fn scope(&self) -> Option<Scope> {
        self.reference.as_ref().map(|r| r.scope)
    }

    fn key(&self) -> &str {
        self.reference.as_ref().map_or(&self.id, |r| &r.revision)
    }

    /// Workflow references belong to a single run, including its rolling
    /// callbacks. Do not retain the run's initial spool in the connection.
    pub fn connection_base(&self) -> Option<Self> {
        (self.reference.is_none() || self.export.slot != "workflow").then(|| self.clone())
    }

    /// Called in writer admission order. Only publish this candidate if the
    /// frame is queued, and only reference it once the writer has claimed it.
    pub fn send(
        previous: Option<&Self>,
        id: &str,
        export: &ProcessComponentExportRef,
        method: &str,
        params: &mut Value,
    ) -> Option<Self> {
        Self::send_scoped(None, previous, id, export, method, params)
    }

    pub fn send_scoped(
        scope: Option<Scope>,
        previous: Option<&Self>,
        id: &str,
        export: &ProcessComponentExportRef,
        method: &str,
        params: &mut Value,
    ) -> Option<Self> {
        let ptr = path(&export.slot, method, params)?;
        let value = params.pointer_mut(ptr)?;
        let next = Self::send_items(scope, previous, id, export, value)?;
        next.hook_trace(params, true)
            .expect("encoding existing JSON");
        Some(next)
    }

    fn send_items(
        scope: Option<Scope>,
        previous: Option<&Self>,
        id: &str,
        export: &ProcessComponentExportRef,
        value: &mut Value,
    ) -> Option<Self> {
        let items = value.as_array()?;
        // A short workflow can grow into a long sequence of tool calls. A
        // packed hook history is already long: keep its base across the
        // threshold so both the next request and the reply can reuse rows.
        let size = weight(value);
        if size < MIN_BYTES
            && export.slot != "workflow"
            && !(export.slot == "hook"
                && items
                    .iter()
                    .any(|row| row["metadata"][REF_FEATURE]["run_v1"].is_u64()))
        {
            return None;
        }
        let previous = previous.filter(|b| b.export == *export && b.scope() == scope);
        if let Some(scope) = scope {
            if !HistoryRef::eligible(items) || size > 2 * chunks::MAX_BATCH_BYTES {
                return None;
            }
            // A sender needs bodies only if the peer can return ranges in
            // a callback or a reply. On local spool failure send plain JSON.
            let reference = HistoryRef::encode(
                scope,
                previous.and_then(|b| b.reference.as_ref()),
                export,
                id,
                value,
                matches!(export.slot.as_str(), "workflow" | "hook"),
            )
            .ok()?;
            return Some(Self::from_ref(id, export, reference));
        }
        if size > LEGACY_MAX_BYTES {
            return None;
        }
        let spans = previous.map(|b| b.matching(items)).unwrap_or_default();
        let next = Self::capture(id, export, items, previous, &spans);
        if let Some(base) = previous {
            base.compact(value, &spans);
        }
        // A seed is explicit: a new SDK connected to an old host must never
        // start emitting callback references on its own.
        if value.is_array() {
            let items = value.take();
            *value = Value::Object(serde_json::Map::from_iter([("history_seed".into(), items)]));
        }
        Some(next)
    }

    /// Decode on the reader thread, before concurrent invocation dispatch.
    pub fn receive(
        previous: Option<&Self>,
        id: &str,
        export: &ProcessComponentExportRef,
        method: &str,
        params: &mut Value,
    ) -> Result<Option<Self>> {
        Self::receive_scoped(None, previous, id, export, method, params)
    }

    pub fn receive_scoped(
        scope: Option<Scope>,
        previous: Option<&Self>,
        id: &str,
        export: &ProcessComponentExportRef,
        method: &str,
        params: &mut Value,
    ) -> Result<Option<Self>> {
        let Some(ptr) = path(&export.slot, method, params) else {
            return Ok(None);
        };
        let Some(value) = params.pointer_mut(ptr).filter(|v| v.is_object()) else {
            return Ok(None);
        };
        let base = Self::receive_items(scope, previous, id, export, value)?;
        base.hook_trace(params, false)?;
        Ok(Some(base))
    }

    fn receive_items(
        scope: Option<Scope>,
        previous: Option<&Self>,
        id: &str,
        export: &ProcessComponentExportRef,
        value: &mut Value,
    ) -> Result<Self> {
        let previous = previous.filter(|b| b.export == *export && b.scope() == scope);
        if let Some(scope) = scope {
            let reference = HistoryRef::decode(
                scope,
                previous.and_then(|b| b.reference.as_ref()),
                export,
                id,
                value,
                true,
            )?;
            return Ok(Self::from_ref(id, export, reference));
        }
        let spans = if let Some(items) = value.get_mut("history_seed") {
            let items = items.take();
            ensure!(
                value.as_object().unwrap().len() == 1,
                "invalid history seed"
            );
            *value = items;
            vec![]
        } else {
            previous
                .filter(|b| b.export == *export)
                .context("missing history base for export")?
                .expand(value)?
        };
        ensure!(
            weight(value) <= LEGACY_MAX_BYTES,
            "history base exceeds retention budget"
        );
        Ok(Self::capture(
            id,
            export,
            value.as_array().context("invalid history array")?,
            previous,
            &spans,
        ))
    }

    // IDs only locate candidate rows. A change to content, tools, attachments
    // or metadata with the same identity must still be sent in full.
    fn matching(&self, items: &[Value]) -> Vec<[usize; 3]> {
        let index: std::collections::HashMap<_, _> = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some((m.get("id")?.as_str()?, i)))
            .collect();
        let mut spans: Vec<[usize; 3]> = vec![];
        let mut cursor = 0;
        for (i, item) in items.iter().enumerate() {
            let start = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|k| index.get(k))
                .copied()
                .unwrap_or(i);
            if start < cursor || self.messages.get(start).map(AsRef::as_ref) != Some(item) {
                continue;
            }
            if let Some([at, src, n]) = spans.last_mut()
                && *at + *n == i
                && *src + *n == start
            {
                *n += 1;
            } else {
                spans.push([i, start, 1]);
            }
            cursor = start + 1;
        }
        spans
    }

    fn compact(&self, value: &mut Value, spans: &[[usize; 3]]) {
        if spans.is_empty() {
            return;
        }
        let added = take_added(value, spans);
        *value = serde_json::json!({"history_base":self.id,"spans":spans});
        value["added"] = added;
    }

    fn expand(&self, value: &mut Value) -> Result<Vec<[usize; 3]>> {
        if value.is_array() {
            return Ok(vec![]);
        }
        let delta: Delta = serde_json::from_value(value.take())?;
        ensure!(
            delta.history_base == self.id && !delta.spans.is_empty(),
            "wrong history base"
        );
        let mut messages = Vec::new();
        let mut cursor = 0;
        let mut added = delta.added.into_iter();
        for &[at, start, n] in &delta.spans {
            ensure!(
                start >= cursor
                    && n > 0
                    && at >= messages.len()
                    && at - messages.len() <= added.len(),
                "invalid history span"
            );
            let shared = self
                .messages
                .get(start..)
                .and_then(|m| m.get(..n))
                .context("invalid history range")?;
            messages.extend(added.by_ref().take(at - messages.len()));
            messages.extend(shared.iter().map(|m| m.as_ref().clone()));
            cursor = start + n;
        }
        messages.extend(added);
        *value = Value::Array(messages);
        Ok(delta.spans)
    }

    fn related(&self, value: &mut Value, encode: bool) -> Result<()> {
        if let Some(reference) = &self.reference {
            if encode {
                if value
                    .as_array()
                    .is_some_and(|items| HistoryRef::eligible(items))
                    && weight(value) <= 2 * chunks::MAX_BATCH_BYTES
                {
                    HistoryRef::encode(
                        reference.scope,
                        Some(reference),
                        &self.export,
                        &self.id,
                        value,
                        false,
                    )?;
                }
            } else if !value.is_array() {
                HistoryRef::decode(
                    reference.scope,
                    Some(reference),
                    &self.export,
                    &self.id,
                    value,
                    false,
                )?;
            }
        } else if encode {
            if let Some(items) = value.as_array() {
                self.compact(value, &self.matching(items));
            }
        } else {
            self.expand(value)?;
        }
        Ok(())
    }

    // A before-model trace records the original input, each accepted rewrite
    // and the final result. Reuse identical rows within this exact commit.
    fn hook_trace(&self, params: &mut Value, encode: bool) -> Result<()> {
        if self.export.slot != "session_storage" {
            return Ok(());
        }
        if let Some(steps) = params
            .pointer_mut("/commit/entry/payload/steps")
            .and_then(Value::as_array_mut)
        {
            for step in steps {
                if let Some(items) = step.pointer_mut("/outcome/response/messages") {
                    self.related(items, encode)?;
                }
            }
        }
        if let Some(items) = params.pointer_mut("/commit/entry/payload/output/request/messages") {
            self.related(items, encode)?;
        }
        Ok(())
    }

    pub fn hook_reply(&self, result: &mut Value, encode: bool) -> Result<()> {
        if self.export.slot == "hook"
            && let Some(items) = result.pointer_mut("/result/messages")
        {
            self.related(items, encode)?;
        }
        Ok(())
    }

    // The first user message of a long run may have been tiny. Advance the
    // callback base on each successful preparation, so previous tool results
    // do not get sent again until the next user turn.
    pub fn begin(&self, method: &str, params: &mut Value, encode: bool) -> Result<Option<Self>> {
        if method != "host.context.prepare" {
            self.callback(method, false, params, encode)?;
            return Ok(None);
        }
        let Some(items) = params.pointer_mut("/input/messages") else {
            return Ok(None);
        };
        let (root, seq) = self.id.split_once('/').unwrap_or((&self.id, "0"));
        let id = format!(
            "{root}/{}",
            seq.parse::<u64>()?
                .checked_add(1)
                .context("history step overflow")?
        );
        if encode {
            Ok(Self::send_items(
                self.scope(),
                Some(self),
                &id,
                &self.export,
                items,
            ))
        } else if items.is_object() {
            Self::receive_items(self.scope(), Some(self), &id, &self.export, items).map(Some)
        } else {
            // Plain, concurrent calls do not participate in the rolling base.
            Ok(None)
        }
    }

    /// A typed preparation caller still owns the exact rows used by begin().
    /// Strip only the canonical identity delta for this particular exchange.
    /// Partial, stale or malformed replies must go through normal decoding.
    pub fn take_unchanged_preparation(&self, result: &mut Value) -> bool {
        if self.export.slot != "workflow" {
            return false;
        }
        let Some(messages) = result.pointer_mut("/output/messages") else {
            return false;
        };
        if let Some(reference) = &self.reference {
            if reference.identity().as_ref() != Some(messages) {
                return false;
            }
        } else if self.messages.is_empty()
            || messages
                != &serde_json::json!({
                    "history_base": self.id,
                    "spans": [[0, 0, self.messages.len()]],
                    "added": [],
                })
        {
            return false;
        }
        *messages = Value::Array(Vec::new());
        true
    }

    pub fn finish(&self, result: &mut Value, encode: bool) -> Result<()> {
        self.callback("host.context.prepare", true, result, encode)
    }

    fn callback(
        &self,
        method: &str,
        response: bool,
        params: &mut Value,
        encode: bool,
    ) -> Result<()> {
        if self.export.slot != "workflow" {
            return Ok(());
        }
        let ptr = match (method, response) {
            ("host.context.prepare", false) => "/input/messages",
            ("host.context.prepare", true) => "/output/messages",
            ("host.model.stream.start" | "host.model.complete", false) => "/request/messages",
            _ => return Ok(()),
        };
        if let Some(value) = params.pointer_mut(ptr) {
            self.related(value, encode)?;
        }
        Ok(())
    }
}

// Storage answers can complete out of order. The host explicitly names the
// reply it still has; a miss is a full response, never a second storage call.
const REPLY: &str = "history_reply_v1";

#[derive(Clone)]
pub struct Stored {
    session: Value,
    base: Base,
}

pub struct Read {
    scope: Option<Scope>,
    session: Value,
    export: ProcessComponentExportRef,
    path: &'static str,
    base: Option<Base>,
}

impl Read {
    pub fn negotiate(
        cache: Option<&Stored>,
        export: &ProcessComponentExportRef,
        method: &str,
        params: &mut Value,
        host: bool,
    ) -> Option<Self> {
        Self::negotiate_scoped(None, cache, export, method, params, host)
    }

    pub fn negotiate_scoped(
        scope: Option<Scope>,
        cache: Option<&Stored>,
        export: &ProcessComponentExportRef,
        method: &str,
        params: &mut Value,
        host: bool,
    ) -> Option<Self> {
        if export.slot != "session_storage" || method != "execute" {
            return None;
        }
        let path = match params.get("operation")?.as_str()? {
            "resume" => "/state/conversation/messages",
            "read_committed_turn" => "/state/messages",
            _ => return None,
        };
        let session = params.pointer("/lease/session")?.clone();
        let base = cache
            .filter(|s| s.session == session && s.base.export == *export && s.base.scope() == scope)
            .map(|s| s.base.clone());
        let map = params.as_object_mut()?;
        let base = if host {
            map.insert(
                REPLY.into(),
                base.as_ref()
                    .map(|s| Value::String(s.key().to_owned()))
                    .unwrap_or_default(),
            );
            base
        } else {
            let requested = map.remove(REPLY)?;
            base.filter(|s| Some(s.key()) == requested.as_str())
        };
        Some(Self {
            scope,
            session,
            export: export.clone(),
            path,
            base,
        })
    }

    pub fn send(&self, id: &str, result: &mut Value) -> Option<Stored> {
        let value = result.pointer_mut(self.path)?;
        let base = Base::send_items(self.scope, self.base.as_ref(), id, &self.export, value)?;
        Some(Stored {
            session: self.session.clone(),
            base,
        })
    }

    pub fn receive(&self, id: &str, result: &mut Value) -> Result<Option<Stored>> {
        let Some(value) = result.pointer_mut(self.path).filter(|v| v.is_object()) else {
            return Ok(None);
        };
        let base = Base::receive_items(self.scope, self.base.as_ref(), id, &self.export, value)?;
        Ok(Some(Stored {
            session: self.session.clone(),
            base,
        }))
    }
}

#[cfg(test)]
mod tests;
