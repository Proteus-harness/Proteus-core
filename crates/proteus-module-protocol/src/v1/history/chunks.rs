//! Multipart transport below history deltas and above newline JSON. Both
//! writers serialize a batch atomically, so a reader only ever owns one
//! incomplete transfer. Nothing reaches RPC routing until the final envelope.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, Write},
};

use super::super::{MAX_COMPONENT_FRAME_BYTES, json_size::serialized_payload_len, parse_wire_id};
use super::{spool, weight, weight_below};

pub const FEATURE: &str = "proteus/history_chunks_v1";
const METHOD: &str = "$/proteus/historyChunk";
const TARGET: usize = 512 * 1024;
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
            "/params/params/prime_history/messages",
            "/params/params/select_history/rows",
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
            const COMMIT: &[&str] = &[
                "/params/params/commit/entry/payload/messages",
                "/params/params/commit/entry/payload/request/messages",
                "/params/params/commit/entry/payload/input/event/request/messages",
                "/params/params/commit/entry/payload/output/request/messages",
            ];
            // These last two field indices are only understood by peers
            // that negotiated history_ref_v1. Legacy commits keep their paths.
            if frame
                .pointer(COMMIT[2])
                .is_some_and(|v| v.get("history_ref").is_some())
            {
                COMMIT
            } else {
                &COMMIT[..2]
            }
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
    } else if value.get("history_base").is_some() || value.get("history_ref").is_some() {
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
    Batch(Batch),
}

/// A preflighted newline stream, never a queue of decoded pages. The writer
/// owns the only handle and reads at pipe speed under one dispatch token.
pub struct Batch {
    file: File,
    len: usize,
}

impl Batch {
    pub fn into_parts(self) -> (File, usize) {
        (self.file, self.len)
    }

    pub fn write_to(mut self, writer: &mut impl Write) -> io::Result<()> {
        if io::copy(&mut self.file, writer)? != self.len as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated history batch",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum SplitError {
    Limit(usize, usize),
    Spool(io::Error),
}

impl From<io::Error> for SplitError {
    fn from(error: io::Error) -> Self {
        Self::Spool(error)
    }
}

impl From<serde_json::Error> for SplitError {
    fn from(error: serde_json::Error) -> Self {
        Self::Spool(error.into())
    }
}

fn write_part(out: &mut impl Write, frame: &Value) -> Result<(), SplitError> {
    serde_json::to_writer(&mut *out, frame)?;
    out.write_all(b"\n")?;
    Ok(())
}

// These RPCs already send a bounded page at a time. Re-chunking it quotes
// each large row, stages the fragments on disk at both ends, then parses
// the same JSON a second time. Keep a normal page in the ordinary queue;
// exceptional single rows, dense objects and smaller peers still use the
// original multipart limits. The allowance includes the page's RPC envelope.
const INLINE_PAGE: usize = 4 * 1024 * 1024 + 64 * 1024;

fn inline_page(frame: &Value, size: usize, limit: usize) -> bool {
    size < limit
        && size <= INLINE_PAGE
        && match frame.get("method").and_then(Value::as_str) {
            Some("hook.invoke") => frame
                .pointer("/params/params/prime_history/messages")
                .is_some_and(Value::is_array),
            None => frame
                .pointer("/result/resume_page")
                .is_some_and(Value::is_object),
            _ => false,
        }
        && weight_below(frame, 2 * INLINE_PAGE)
}

/// Move complete rows into pages. Leave small exchanges byte-for-byte intact.
/// Neither a budget violation nor an I/O failure publishes a partial batch.
pub fn split(frame: Value, limit: usize) -> Result<Outgoing, SplitError> {
    split_measured(frame, limit).map(|(outgoing, _)| outgoing)
}

/// If selecting an unchanged single frame required sizing it, return its
/// exact compact JSON length, excluding the newline. A split never supplies
/// the original envelope's size alongside a transformed frame.
pub fn split_measured(
    mut frame: Value,
    limit: usize,
) -> Result<(Outgoing, Option<usize>), SplitError> {
    let fields = paths(&frame);
    let target = TARGET.min(limit);
    // At most six bytes per byte of string (a JSON control escape). Stop
    // estimating once we cannot prove the single-frame fast path. Exact byte
    // and weight accounting below still walk the entire parts they charge.
    if fields.is_empty()
        || weight_below(&frame, target / 6)
        || !fields
            .iter()
            .any(|path| field(&mut frame, path).is_some_and(|v| v.is_array()))
    {
        return Ok((Outgoing::Single(frame), None));
    }
    let size = bytes(&frame);
    if size < target || inline_page(&frame, size, limit) {
        return Ok((Outgoing::Single(frame), Some(size)));
    }
    let Some(id) = frame.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return Ok((Outgoing::Single(frame), Some(size)));
    };
    let mut out = BufWriter::with_capacity(64 * 1024, spool::create()?);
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
                write_part(
                    &mut out,
                    &part(&id, index, offset, Value::Array(std::mem::take(&mut page))),
                )?;
                offset = next;
                size = header(offset);
            }
            size += usize::from(!page.is_empty()) + len;
            if size > target {
                if len > MAX_COMPONENT_FRAME_BYTES {
                    return Err(SplitError::Limit(len, MAX_COMPONENT_FRAME_BYTES));
                }
                budget.charge_weight(weight(&row))?;
                fragment_row(
                    &row,
                    len,
                    target,
                    |fragment| {
                        let frame = part(&id, index, offset, fragment);
                        budget.charge(bytes(&frame) + 1, 0)?;
                        write_part(&mut out, &frame)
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
            write_part(&mut out, &part(&id, index, offset, Value::Array(page)))?;
        }
    }
    if budget.parts == 0 {
        return Ok((Outgoing::Single(frame), None));
    }
    // Missing all parts (or a whole field) must not look like a normal RPC.
    frame["history_chunk_count"] = Value::from(budget.parts);
    let size = bytes(&frame) + 1;
    if size > limit {
        return Err(SplitError::Limit(size, limit));
    }
    budget.charge(size, weight(&frame))?;
    write_part(&mut out, &frame)?;
    out.flush()?;
    let mut file = out.into_inner().map_err(|e| e.into_error())?;
    file.rewind()?;
    Ok((
        Outgoing::Batch(Batch {
            file,
            len: budget.bytes,
        }),
        None,
    ))
}

// Serialize straight into a bounded UTF-8 window. Compact JSON contains no
// raw controls; quoting a fragment can at most double its byte count.
fn fragment_row(
    row: &Value,
    total: usize,
    target: usize,
    mut emit: impl FnMut(Value) -> Result<(), SplitError>,
    envelope: usize,
) -> Result<(), SplitError> {
    let overhead = envelope + bytes(&json!({"start":total,"total":total,"text":""}));
    let capacity = target.saturating_sub(overhead) / 2;
    if capacity < 4 {
        return Err(SplitError::Limit(overhead + 8, target));
    }
    let mut start = 0;
    let mut sink = FragmentWriter {
        buffer: String::with_capacity(capacity),
        capacity,
        error: None,
        emit: |text: String| {
            let mut fragment = json!({"start":start,"total":total});
            start += text.len();
            fragment["text"] = Value::String(text);
            emit(fragment)
        },
    };
    let result = serde_json::to_writer(&mut sink, row);
    if let Some(error) = sink.error {
        return Err(error);
    }
    result?;
    if !sink.buffer.is_empty() {
        (sink.emit)(sink.buffer)?;
    }
    Ok(())
}

struct FragmentWriter<F> {
    buffer: String,
    capacity: usize,
    error: Option<SplitError>,
    emit: F,
}

impl<F: FnMut(String) -> Result<(), SplitError>> Write for FragmentWriter<F> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // serde_json's compact formatter writes complete UTF-8 string slices
        // and ASCII escapes. Do not copy or rescan an arbitrarily large row.
        let mut text = std::str::from_utf8(data).map_err(io::Error::other)?;
        while !text.is_empty() {
            let n = text.floor_char_boundary(self.capacity - self.buffer.len());
            self.buffer.push_str(&text[..n]);
            text = &text[n..];
            if !text.is_empty() {
                let full =
                    std::mem::replace(&mut self.buffer, String::with_capacity(self.capacity));
                if let Err(error) = (self.emit)(full) {
                    self.error = Some(error);
                    return Err(io::Error::other("failed to emit history fragment"));
                }
            }
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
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
    fn charge(&mut self, size: usize, weight: usize) -> Result<(), SplitError> {
        self.parts += 1;
        self.bytes = self.bytes.saturating_add(size);
        if self.parts > MAX_PARTS || self.bytes > MAX_BATCH_BYTES {
            return Err(SplitError::Limit(self.bytes, MAX_BATCH_BYTES));
        }
        self.charge_weight(weight)
    }

    fn charge_weight(&mut self, weight: usize) -> Result<(), SplitError> {
        self.weight = self.weight.saturating_add(weight);
        if self.weight > MAX_WEIGHT {
            return Err(SplitError::Limit(self.weight, MAX_WEIGHT));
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
    fields: Vec<(usize, usize)>,
    fragment: Option<(usize, usize)>,
    spool: Option<BufWriter<File>>,
    discard: bool,
    budget: Budget,
}

impl Receiver {
    /// Already charged compact JSON lines, excluding the final envelope.
    #[cfg(feature = "host")]
    pub(crate) fn staged_bytes(&self) -> usize {
        self.budget.bytes
    }

    /// Cancel an in-progress terminal reply. Keep consuming and checking the
    /// atomic stream to its envelope so the next invocation stays in sync.
    pub fn cancel(&mut self, id: &str) {
        if self.id.as_deref() == Some(id) {
            self.spool = None;
            self.discard = true;
        }
    }

    #[cfg(feature = "host")]
    pub(crate) fn reply_id(frame: &Value) -> Option<&str> {
        if frame.get("method")?.as_str()? != METHOD {
            return None;
        }
        frame.pointer("/params/id")?.as_str()
    }

    pub fn finish(&self) -> Result<()> {
        ensure!(self.id.is_none(), "incomplete history transfer");
        Ok(())
    }

    pub fn receive(&mut self, frame: Value) -> Result<Option<Value>> {
        self.receive_or_discard(frame, false)
    }

    pub(crate) fn receive_or_discard(
        &mut self,
        frame: Value,
        canceled: bool,
    ) -> Result<Option<Value>> {
        self.discard |= canceled;
        let result = self.accept(frame);
        if !matches!(result, Ok(None)) {
            *self = Self::default();
        }
        result
    }

    fn accept(&mut self, mut frame: Value) -> Result<Option<Value>> {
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
                self.fields.push((part.field, 0));
            }
            let (index, rows) = self.fields.last_mut().unwrap();
            ensure!(
                *index == part.field && *rows == part.offset,
                "out-of-order history chunk"
            );
            if self.spool.is_none() && !self.discard {
                self.spool = Some(BufWriter::with_capacity(64 * 1024, spool::create()?));
            }
            match part.rows {
                Value::Array(page) => {
                    ensure!(
                        self.fragment.is_none() && !page.is_empty(),
                        "invalid history page"
                    );
                    self.budget
                        .charge_weight(weight_rows(&page))
                        .map_err(|_| anyhow::anyhow!("history transfer exceeded memory budget"))?;
                    *rows += page.len();
                    let Some(spool) = self.spool.as_mut() else {
                        return Ok(None);
                    };
                    for row in page {
                        let len = bytes(&row);
                        ensure!(len <= MAX_COMPONENT_FRAME_BYTES, "oversized history row");
                        spool.write_all(&(len as u32).to_le_bytes())?;
                        serde_json::to_writer(&mut *spool, &row)?;
                    }
                }
                value => {
                    let Fragment { start, total, text } = serde_json::from_value(value)?;
                    let (expected, buffer) = self.fragment.get_or_insert((total, 0));
                    ensure!(
                        total <= MAX_COMPONENT_FRAME_BYTES
                            && total == *expected
                            && !text.is_empty()
                            && start == *buffer
                            && text.len() <= total.saturating_sub(start),
                        "invalid history fragment"
                    );
                    if let Some(spool) = self.spool.as_mut() {
                        if start == 0 {
                            spool.write_all(&(total as u32).to_le_bytes())?;
                        }
                        spool.write_all(text.as_bytes())?;
                    }
                    *buffer += text.len();
                    if *buffer < total {
                        return Ok(None);
                    }
                    self.fragment = None;
                    *rows += 1;
                }
            }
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
        for &(index, rows) in &self.fields {
            let target = paths
                .get(index)
                .and_then(|path| field(&mut frame, path))
                .context("invalid history field")?;
            ensure!(
                *target == json!({"history_chunks":rows}),
                "incomplete history field"
            );
        }
        for (i, path) in paths.iter().enumerate() {
            if field(&mut frame, path).is_some_and(|v| v.get("history_chunks").is_some()) {
                ensure!(
                    self.fields.iter().any(|(index, _)| *index == i),
                    "missing history field"
                );
            }
        }
        if self.discard {
            ensure!(
                frame.get("result").is_some() && frame.get("method").is_none(),
                "expected canceled terminal response"
            );
            frame["result"] = Value::Null;
            return Ok(Some(frame));
        }
        // Validate the entire envelope before constructing the one array
        // required by the existing RPC interface. Recount fragmented values
        // from their decoded representation as well as ordinary rows.
        let spool = self.spool.as_mut().context("missing history spool")?;
        spool.flush()?;
        spool.rewind()?;
        let mut reader = BufReader::with_capacity(64 * 1024, spool.get_ref());
        let mut scratch = Vec::new();
        self.budget.weight = weight(&frame);
        for &(index, count) in &self.fields {
            let mut rows = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let mut len = [0; 4];
                reader.read_exact(&mut len)?;
                let row =
                    spool::read_json(&mut reader, u32::from_le_bytes(len) as usize, &mut scratch)
                        .context("invalid history spool row")?;
                self.budget
                    .charge_weight(weight(&row))
                    .map_err(|_| anyhow::anyhow!("history transfer exceeded memory budget"))?;
                rows.push(row);
            }
            *field(&mut frame, paths[index]).unwrap() = Value::Array(rows);
        }
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests;
