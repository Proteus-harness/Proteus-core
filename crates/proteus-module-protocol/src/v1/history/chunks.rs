//! Multipart transport below history deltas and above newline JSON. Both
//! writers serialize a batch atomically, so a reader only ever owns one
//! incomplete transfer. Nothing reaches RPC routing until the final envelope.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{MAX_COMPONENT_FRAME_BYTES, json_size::serialized_payload_len, parse_wire_id};
use super::weight;

pub const FEATURE: &str = "proteus/history_chunks_v1";
const METHOD: &str = "$/proteus/historyChunk";
const TARGET: usize = 4 * 1024 * 1024;
pub const MAX_BATCH_BYTES: usize = 512 * 1024 * 1024;
const MAX_WEIGHT: usize = 2 * MAX_BATCH_BYTES;
const MAX_PARTS: usize = 65_536;

// Only these arrays may leave their envelope. In particular a large tool
// argument, cache blob or notification still has the ordinary frame limit.
// Indices are wire identifiers: only append to each list within this version.
fn paths(frame: &Value) -> &'static [&'static str] {
    match frame.get("method").and_then(Value::as_str) {
        Some("run") => &[
            "/params/params/history",
            "/params/params/runtime/continuation/history/new_messages",
            "/params/params/runtime/continuation/history/history_replacement",
        ],
        Some("stream" | "host.model.stream.start" | "host.model.complete") => {
            &["/params/params/request/messages"]
        }
        Some("hook.invoke") => &[
            "/params/params/event/history",
            "/params/params/event/request/messages",
            "/params/params/event/input/messages",
            "/params/params/event/output/messages",
            "/params/params/conversation/messages",
            "/params/params/event/input/request/messages",
        ],
        Some("host.context.prepare") => &[
            "/params/params/input/messages",
            "/params/params/input/request/messages",
        ],
        Some("host.history.checkpoint") => &[
            "/params/params/history/new_messages",
            "/params/params/history/history_replacement",
        ],
        Some("execute")
            if frame
                .pointer("/params/params/operation")
                .and_then(Value::as_str)
                == Some("commit") =>
        {
            &[
                "/params/params/commit/entry/payload/messages",
                "/params/params/commit/entry/payload/request/messages",
            ]
        }
        None if frame.get("result").is_some() => &[
            "/result/messages",
            "/result/output/messages",
            "/result/history/new_messages",
            "/result/history/history_replacement",
            "/result/result/messages",
            "/result/result/output/messages",
            "/result/result/new_messages",
            "/result/result/history_replacement",
            "/result/failure/history/new_messages",
            "/result/failure/history/history_replacement",
            "/result/conversation/messages",
            "/result/state/conversation/messages",
            "/result/state/messages",
            "/result/projection/state/conversation/messages",
            "/result/ack/record/entry/payload/messages",
            "/result/ack/record/entry/payload/request/messages",
        ],
        _ => &[],
    }
}

// A negotiated delta can itself exceed a frame (notably its initial seed).
fn field<'a>(frame: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    let value = frame.pointer_mut(path)?;
    if value.get("history_seed").is_some() {
        value.get_mut("history_seed")
    } else if value.get("history_base").is_some() {
        value.get_mut("added")
    } else {
        Some(value)
    }
}

fn bytes(value: &Value) -> usize {
    serialized_payload_len(value).expect("JSON Value is serializable")
}

fn part(id: &str, field: usize, offset: usize, rows: Value) -> Value {
    let mut frame = json!({"jsonrpc":"2.0", "method":METHOD,
        "params":{"id":id,"field":field,"offset":offset}});
    frame["params"]["rows"] = rows;
    frame
}

pub enum Outgoing {
    Single(Value),
    Batch(Vec<Value>),
}

/// Move complete rows into pages. Leave small exchanges byte-for-byte intact.
/// Error = (required bytes, limit); no frame has been published at this point.
pub fn split(mut frame: Value, limit: usize) -> Result<Outgoing, (usize, usize)> {
    let fields = paths(&frame);
    let target = TARGET.min(limit);
    // At most six bytes per byte of string (a JSON control escape). Don't
    // serialize ordinary traffic a second time just to decide whether to page.
    if fields.is_empty()
        || weight(&frame) < target / 6
        || !fields
            .iter()
            .any(|path| field(&mut frame, path).is_some_and(|v| v.is_array()))
        || bytes(&frame) < target
    {
        return Ok(Outgoing::Single(frame));
    }
    let Some(id) = frame.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return Ok(Outgoing::Single(frame));
    };
    let mut parts = Vec::new();
    let mut budget = Budget::default();
    for (index, path) in fields.iter().enumerate() {
        let Some(value) =
            field(&mut frame, path).filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        else {
            continue;
        };
        let Value::Array(rows) = value.take() else {
            unreachable!()
        };
        *value = json!({"history_chunks":rows.len()});
        let mut offset = 0;
        let mut page = Vec::new();
        let header = |offset| bytes(&part(&id, index, offset, json!([]))) + 1; // newline
        let mut size = header(offset);
        for row in rows {
            let len = bytes(&row);
            if !page.is_empty() && size + 1 + len > target {
                let next = offset + page.len();
                budget.charge(size, weight_rows(&page))?;
                parts.push(part(
                    &id,
                    index,
                    offset,
                    Value::Array(std::mem::take(&mut page)),
                ));
                offset = next;
                size = header(offset);
            }
            size += usize::from(!page.is_empty()) + len;
            if size > limit {
                if len > MAX_COMPONENT_FRAME_BYTES {
                    return Err((len, MAX_COMPONENT_FRAME_BYTES));
                }
                budget.charge_weight(weight(&row))?;
                fragment_row(
                    &row,
                    target,
                    |fragment| {
                        let frame = part(&id, index, offset, fragment);
                        budget.charge(bytes(&frame) + 1, 0)?;
                        parts.push(frame);
                        Ok(())
                    },
                    header(offset) - 2,
                )?;
                offset += 1;
                size = header(offset);
                continue;
            }
            page.push(row);
        }
        if !page.is_empty() {
            budget.charge(size, weight_rows(&page))?;
            parts.push(part(&id, index, offset, Value::Array(page)));
        }
    }
    if parts.is_empty() {
        return Ok(Outgoing::Single(frame));
    }
    // Missing all parts (or a whole field) must not look like a normal RPC.
    frame["history_chunk_count"] = Value::from(parts.len());
    let size = bytes(&frame) + 1;
    if size > limit {
        return Err((size, limit));
    }
    budget.charge(size, weight(&frame))?;
    parts.push(frame);
    Ok(Outgoing::Batch(parts))
}

// Only an individual oversized row needs a byte buffer. The compact JSON
// contains no raw controls, so quoting it can at most double the byte count.
fn fragment_row(
    row: &Value,
    target: usize,
    mut emit: impl FnMut(Value) -> Result<(), (usize, usize)>,
    envelope: usize,
) -> Result<(), (usize, usize)> {
    let encoded = serde_json::to_string(row).expect("JSON Value");
    let mut start = 0;
    while start < encoded.len() {
        let mut fragment = json!({"start":start,"total":encoded.len(),"text":""});
        let overhead = envelope + bytes(&fragment);
        let end = encoded
            .floor_char_boundary((start + target.saturating_sub(overhead) / 2).min(encoded.len()));
        if start == end {
            return Err((overhead + 8, target));
        }
        fragment["text"] = Value::String(encoded[start..end].to_owned());
        emit(fragment)?;
        start = end;
    }
    Ok(())
}

fn weight_rows(rows: &[Value]) -> usize {
    rows.iter().map(weight).sum()
}

#[derive(Default)]
struct Budget {
    parts: usize,
    bytes: usize,
    weight: usize,
}

impl Budget {
    fn charge(&mut self, size: usize, weight: usize) -> Result<(), (usize, usize)> {
        self.parts += 1;
        self.bytes = self.bytes.saturating_add(size);
        if self.parts > MAX_PARTS || self.bytes > MAX_BATCH_BYTES {
            return Err((self.bytes, MAX_BATCH_BYTES));
        }
        self.charge_weight(weight)
    }

    fn charge_weight(&mut self, weight: usize) -> Result<(), (usize, usize)> {
        self.weight = self.weight.saturating_add(weight);
        if self.weight > MAX_WEIGHT {
            return Err((self.weight, MAX_WEIGHT));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    id: String,
    field: usize,
    offset: usize,
    rows: Value,
}

impl Part {
    fn from_frame_params(value: Value) -> serde_json::Result<Self> {
        // A decoded frame already owns every history row. Serde's Value
        // visitor would recursively rebuild its arrays and maps here.
        fn index(value: &Value) -> Option<usize> {
            value.as_u64()?.try_into().ok()
        }

        let Value::Object(mut fields) = value else {
            return serde_json::from_value(value);
        };
        if fields.len() == 4
            && fields.get("id").is_some_and(Value::is_string)
            && fields.contains_key("rows")
            && let Some(field) = fields.get("field").and_then(index)
            && let Some(offset) = fields.get("offset").and_then(index)
        {
            let Some(Value::String(id)) = fields.remove("id") else {
                unreachable!("checked part id")
            };
            let rows = fields.remove("rows").expect("checked part rows");
            return Ok(Self {
                id,
                field,
                offset,
                rows,
            });
        }
        // Keep the strict original decoder and its validation order and
        // diagnostics for every other field layout.
        serde_json::from_value(Value::Object(fields))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fragment {
    start: usize,
    total: usize,
    text: String,
}

#[derive(Default)]
pub struct Receiver {
    id: Option<String>,
    fields: Vec<(usize, Vec<Value>)>,
    fragment: Option<(usize, String)>,
    budget: Budget,
}

impl Receiver {
    pub fn finish(&self) -> Result<()> {
        ensure!(self.id.is_none(), "incomplete history transfer");
        Ok(())
    }

    pub fn receive(&mut self, mut frame: Value) -> Result<Option<Value>> {
        if frame.get("method").and_then(Value::as_str) == Some(METHOD) {
            ensure!(
                frame["jsonrpc"] == "2.0" && frame.as_object().unwrap().len() == 3,
                "invalid history chunk envelope"
            );
            let size = bytes(&frame) + 1;
            let part = Part::from_frame_params(frame["params"].take())?;
            ensure!(
                part.id.len() <= 43 && parse_wire_id(&part.id)?.sequence != 0,
                "invalid history chunk"
            );
            self.budget
                .charge(size, 0)
                .map_err(|_| anyhow::anyhow!("history transfer exceeded budget"))?;
            ensure!(
                self.id.get_or_insert(part.id.clone()) == &part.id,
                "mixed history ids"
            );
            if self
                .fields
                .last()
                .is_none_or(|(index, _)| *index < part.field)
            {
                ensure!(self.fragment.is_none(), "interrupted history row");
                self.fields.push((part.field, Vec::new()));
            }
            let (index, rows) = self.fields.last_mut().unwrap();
            ensure!(
                *index == part.field && rows.len() == part.offset,
                "out-of-order history chunk"
            );
            let page = match part.rows {
                Value::Array(page) => {
                    ensure!(
                        self.fragment.is_none() && !page.is_empty(),
                        "invalid history page"
                    );
                    page
                }
                value => {
                    let Fragment { start, total, text } = serde_json::from_value(value)?;
                    let (expected, buffer) =
                        self.fragment.get_or_insert_with(|| (total, String::new()));
                    ensure!(
                        total <= MAX_COMPONENT_FRAME_BYTES
                            && total == *expected
                            && !text.is_empty()
                            && start == buffer.len()
                            && text.len() <= total.saturating_sub(start),
                        "invalid history fragment"
                    );
                    buffer.push_str(&text);
                    if buffer.len() < total {
                        return Ok(None);
                    }
                    let row =
                        serde_json::from_str(buffer).context("invalid fragmented history row")?;
                    self.fragment = None;
                    vec![row]
                }
            };
            self.budget
                .charge_weight(weight_rows(&page))
                .map_err(|_| anyhow::anyhow!("history transfer exceeded memory budget"))?;
            rows.extend(page);
            return Ok(None);
        }
        let Some(id) = self.id.take() else {
            ensure!(
                frame.get("history_chunk_count").is_none(),
                "missing history chunks"
            );
            return Ok(Some(frame));
        };
        ensure!(
            frame.get("id").and_then(Value::as_str) == Some(&id),
            "interrupted history transfer"
        );
        ensure!(
            self.fragment.is_none() && frame["history_chunk_count"] == self.budget.parts,
            "incomplete history transfer"
        );
        self.budget
            .charge(bytes(&frame) + 1, weight(&frame))
            .map_err(|_| anyhow::anyhow!("history transfer exceeded budget"))?;
        frame.as_object_mut().unwrap().remove("history_chunk_count");
        let paths = paths(&frame);
        for (index, rows) in self.fields.drain(..) {
            let target = paths
                .get(index)
                .and_then(|path| field(&mut frame, path))
                .context("invalid history field")?;
            ensure!(
                *target == json!({"history_chunks":rows.len()}),
                "incomplete history field"
            );
            *target = Value::Array(rows);
        }
        self.budget = Budget::default();
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests;
