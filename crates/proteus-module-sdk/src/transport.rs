use std::{
    collections::HashMap,
    io::{BufRead, BufWriter, Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

use anyhow::{Context, Result, anyhow, bail};
use proteus_contracts::contracts::ProcessModuleCallbackParams;
use proteus_module_protocol::{ProcessModuleRpcError, v1::history::chunks};
use serde_json::{Value, json};

const MAX_PENDING_CALLBACKS: usize = 256;
const STAGED_FRAME_BYTES: usize = 4 * 1024;

pub struct FrameReader {
    reader: Box<dyn BufRead>,
    max_frame_bytes: usize,
}

impl FrameReader {
    pub fn new(reader: impl BufRead + 'static, max_frame_bytes: usize) -> Self {
        Self {
            reader: Box::new(reader),
            max_frame_bytes,
        }
    }

    pub fn read(&mut self) -> Result<Option<Value>> {
        let limit = self.max_frame_bytes.saturating_add(1);
        let mut line = Vec::new();
        loop {
            let buffered = match self.reader.fill_buf() {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if buffered.is_empty() {
                return Ok(None);
            }
            let prefix = &buffered[..buffered.len().min(limit)];
            if let Some(end) = prefix.iter().position(|&byte| byte == b'\n') {
                // Value owns its contents. Consume the same complete line
                // after parsing without allocating a second raw byte buffer.
                let frame = read_worker_line(&prefix[..=end], self.max_frame_bytes);
                self.reader.consume(end + 1);
                if let Some(frame) = frame? {
                    return Ok(Some(frame));
                }
                continue;
            }

            // Only split/unterminated frames need owned bytes. Consume at most
            // the former read_until limit, even if the reader buffered more.
            line.clear();
            line.extend_from_slice(prefix);
            let consumed = prefix.len();
            self.reader.consume(consumed);
            if consumed < limit {
                (&mut self.reader)
                    .take((limit - consumed) as u64)
                    .read_until(b'\n', &mut line)?;
            }
            if let Some(frame) = read_worker_line(&line, self.max_frame_bytes)? {
                return Ok(Some(frame));
            }
        }
    }
}

fn read_worker_line(line: &[u8], limit: usize) -> Result<Option<Value>> {
    if line.len() > limit {
        bail!("worker input frame exceeded {limit} bytes");
    }
    let line = std::str::from_utf8(line).context("worker received non-UTF8 JSON")?;
    if line.trim().is_empty() {
        Ok(None)
    } else {
        serde_json::from_str(line)
            .context("worker received malformed newline JSON")
            .map(Some)
    }
}

type CallbackResult = Result<Value, ProcessModuleRpcError>;

/// Shared output and callback routing. stdin is intentionally absent: only the
/// dispatch loop owns the reader, while invocation threads wait on their own
/// callback channels.
pub struct ModuleTransport {
    generation: u64,
    closed: AtomicBool,
    writer: Mutex<BufWriter<Box<dyn Write + Send>>>,
    callbacks: Mutex<HashMap<String, mpsc::SyncSender<CallbackResult>>>,
    next_callback_sequence: AtomicU64,
    max_frame_bytes: usize,
    chunks: bool,
}

impl ModuleTransport {
    pub fn new(
        generation: u64,
        writer: impl Write + Send + 'static,
        max_frame_bytes: usize,
        chunks: bool,
    ) -> Self {
        Self {
            generation,
            closed: AtomicBool::new(false),
            writer: Mutex::new(BufWriter::new(Box::new(writer))),
            callbacks: Mutex::new(HashMap::new()),
            next_callback_sequence: AtomicU64::new(1),
            max_frame_bytes,
            chunks,
        }
    }

    pub fn write(&self, value: Value) -> Result<()> {
        // One producer at a time may stage pages. A blocked stdout applies
        // backpressure before other producers open more temporary batches.
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| anyhow!("worker writer lock poisoned"))?;
        let (outgoing, measured) = if self.chunks {
            chunks::split_measured(value, self.max_frame_bytes).map_err(|error| match error {
                chunks::SplitError::Limit(bytes, limit) => {
                    anyhow!("worker history transfer requires {bytes} bytes, limit {limit}")
                }
                chunks::SplitError::Spool(error) => {
                    anyhow!(error).context("worker history spool failed")
                }
            })?
        } else {
            (chunks::Outgoing::Single(value), None)
        };
        match outgoing {
            chunks::Outgoing::Single(frame) => {
                if let Some(bytes) = measured.filter(|&bytes| bytes > STAGED_FRAME_BYTES) {
                    // The splitter measured this exact unmodified Value. Its
                    // length excludes the required newline, as preflight did.
                    if bytes >= self.max_frame_bytes {
                        return Err(serde_json::Error::io(frame_budget_error()).into());
                    }
                    serde_json::to_writer(&mut *writer, &frame)?;
                } else {
                    // Small frames benefit from staging while counting. A
                    // larger unmeasured frame still needs full preflight.
                    let mut staged = [0; STAGED_FRAME_BYTES];
                    let mut counter = FramePreflight {
                        remaining: self.max_frame_bytes.saturating_sub(1),
                        written: 0,
                        staged: &mut staged,
                    };
                    serde_json::to_writer(&mut counter, &frame)?;
                    if let Some(payload) = counter.staged.get(..counter.written) {
                        writer.write_all(payload)?;
                    } else {
                        serde_json::to_writer(&mut *writer, &frame)?;
                    }
                }
                writer.write_all(b"\n")?;
            }
            chunks::Outgoing::Batch(batch) => batch.write_to(&mut *writer)?,
        }
        writer.flush()?;
        Ok(())
    }

    pub fn call_host(&self, invocation_id: &str, method: &str, params: Value) -> Result<Value> {
        let sequence = self.next_callback_sequence.fetch_add(1, Ordering::Relaxed);
        if sequence == 0 {
            bail!("callback id sequence overflowed");
        }
        let id = format!("m:{}:{sequence}", self.generation);
        let (sender, receiver) = mpsc::sync_channel(1);
        {
            let mut callbacks = self
                .callbacks
                .lock()
                .map_err(|_| anyhow!("worker callback map poisoned"))?;
            if self.is_closed() {
                bail!("component transport is closed");
            }
            if callbacks.len() >= MAX_PENDING_CALLBACKS {
                bail!("worker pending callback capacity is exhausted");
            }
            if callbacks.insert(id.clone(), sender).is_some() {
                bail!("worker callback id was reused: {id}");
            }
        }
        // Do not retain the encoded request while waiting for the host.
        if let Err(error) = self.write(callback_request(
            &id,
            method,
            ProcessModuleCallbackParams {
                invocation_id: invocation_id.to_owned(),
                params,
            },
        )) {
            self.remove_callback(&id);
            return Err(error).context("failed to write host callback request");
        }
        receiver
            .recv()
            .map_err(|_| anyhow!("host callback {id} was abandoned"))?
            .map_err(anyhow::Error::from)
    }

    pub fn complete_callback(&self, id: &str, result: CallbackResult) -> Result<()> {
        let sender = self
            .callbacks
            .lock()
            .map_err(|_| anyhow!("worker callback map poisoned"))?
            .remove(id)
            .ok_or_else(|| anyhow!("callback response references unknown id {id:?}"))?;
        sender
            .send(result)
            .map_err(|_| anyhow!("callback waiter {id:?} disappeared"))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Close under the callback-map lock, so a concurrent invocation cannot
    /// enqueue a waiter after EOF has drained all pending callback senders.
    pub fn close(&self) {
        if let Ok(mut callbacks) = self.callbacks.lock() {
            self.closed.store(true, Ordering::SeqCst);
            callbacks.clear();
        }
    }

    fn remove_callback(&self, id: &str) {
        if let Ok(mut callbacks) = self.callbacks.lock() {
            callbacks.remove(id);
        }
    }
}

fn frame_budget_error() -> std::io::Error {
    std::io::Error::other("worker output frame exceeded its configured byte budget")
}

struct FramePreflight<'a> {
    remaining: usize,
    written: usize,
    staged: &'a mut [u8],
}

impl Write for FramePreflight<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(frame_budget_error());
        }
        let end = self.written + bytes.len();
        if let Some(slot) = self.staged.get_mut(self.written..end) {
            slot.copy_from_slice(bytes);
        }
        self.written = end;
        self.remaining -= bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn callback_request(id: &str, method: &str, callback: ProcessModuleCallbackParams) -> Value {
    let ProcessModuleCallbackParams {
        invocation_id,
        params,
    } = callback;
    // The callback payload is already JSON. Move it into the same envelope
    // rather than feeding it through the Value serializer again.
    let mut body = serde_json::Map::new();
    body.insert("invocation_id".into(), Value::String(invocation_id));
    body.insert("params".into(), params);
    let mut frame = json!({"jsonrpc": "2.0", "id": id, "method": method});
    frame["params"] = Value::Object(body);
    frame
}

pub fn rpc_success(id: &str, result: Value) -> Value {
    // The result is already JSON. Move it into the envelope instead of
    // serializing it into a second Value tree (potentially a full record page).
    let mut frame = json!({"jsonrpc": "2.0", "id": id});
    frame["result"] = result;
    frame
}

pub fn rpc_error(id: &str, error: ProcessModuleRpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
        io::{BufReader, Cursor},
        sync::Arc,
    };

    thread_local! {
        static READ_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    struct ReadAllocator;

    #[global_allocator]
    static READ_ALLOCATOR: ReadAllocator = ReadAllocator;

    unsafe impl GlobalAlloc for ReadAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = READ_ALLOCATIONS.try_with(|count| count.set(count.get().map(|n| n + 1)));
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[test]
    fn buffered_blank_and_scalar_frames_need_no_raw_line_allocation() {
        let mut reader = FrameReader::new(Cursor::new(b" \r\n0\n"), 16);
        READ_ALLOCATIONS.with(|count| count.set(Some(0)));
        let received = reader.read();
        let allocations = READ_ALLOCATIONS.with(|count| count.replace(None).unwrap());
        assert_eq!(received.unwrap(), Some(json!(0)));
        assert_eq!(
            allocations, 0,
            "complete buffered scalar allocated raw bytes"
        );
    }

    #[test]
    fn buffered_and_split_lines_preserve_boundaries_and_eof_frames() {
        for capacity in [1, 3, 32] {
            let input = b" \r\n{\"a\":1}\r\nnull\n42";
            let stream = BufReader::with_capacity(capacity, Cursor::new(input));
            let mut reader = FrameReader::new(stream, 32);
            assert_eq!(reader.read().unwrap(), Some(json!({"a":1})));
            assert_eq!(reader.read().unwrap(), Some(Value::Null));
            assert_eq!(reader.read().unwrap(), Some(json!(42)));
            assert_eq!(reader.read().unwrap(), None);
        }

        for capacity in [1, 8] {
            let input = b"123\n0\n";
            let stream = BufReader::with_capacity(capacity, Cursor::new(input));
            let mut reader = FrameReader::new(stream, 3);
            assert_eq!(
                reader.read().unwrap_err().to_string(),
                "worker input frame exceeded 3 bytes"
            );
            assert_eq!(reader.read().unwrap(), Some(json!(0)));
        }
    }

    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn success_envelope_preserves_opaque_result_without_copying_its_payload() {
        let result = json!({"nested": [null, {"text": "a nonempty owned response"}]});
        let text = result["nested"][1]["text"].as_str().unwrap().as_ptr();
        let expected =
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": "h:1:9", "result": result}))
                .unwrap();
        let frame = rpc_success("h:1:9", result);
        assert_eq!(serde_json::to_vec(&frame).unwrap(), expected);
        let actual = frame["result"]["nested"][1]["text"].as_str().unwrap();
        assert_eq!(actual.as_ptr(), text);
    }

    #[test]
    fn callback_request_preserves_wire_and_moves_nested_payload() {
        let callback = ProcessModuleCallbackParams {
            invocation_id: "h:7:66".into(),
            params: json!({"nested": [null, {"text": "Ж🦀".repeat(32_768)}]}),
        };
        let expected = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": "m:7:11", "method": "example", "params": callback
        }))
        .unwrap();
        let text = callback.params["nested"][1]["text"]
            .as_str()
            .unwrap()
            .as_ptr();
        let frame = callback_request("m:7:11", "example", callback);
        assert_eq!(serde_json::to_vec(&frame).unwrap(), expected);
        assert_eq!(
            frame["params"]["params"]["nested"][1]["text"]
                .as_str()
                .unwrap()
                .as_ptr(),
            text
        );
    }

    #[test]
    fn oversized_output_is_rejected_before_any_frame_bytes_are_written() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let transport = ModuleTransport::new(1, Capture(bytes.clone()), 64, false);
        assert!(transport.write(json!({"large":"x".repeat(64)})).is_err());
        assert!(bytes.lock().unwrap().is_empty());
        transport.write(json!({"ok":true})).unwrap();
        assert_eq!(&*bytes.lock().unwrap(), b"{\"ok\":true}\n");
    }

    #[test]
    fn inline_resume_frame_reuses_only_exact_complete_payload_sizes() {
        let rows = (0..7)
            .map(|n| json!({"id": n, "text": "é🦀\n\t\0".repeat(32768)}))
            .collect::<Vec<_>>();
        let frame = json!({"jsonrpc":"2.0","id":"h:1:7","result":{
            "resume_page":{"offset":0,"total":7,"done":true},
            "conversation":{"messages":rows}
        }});
        let mut expected = serde_json::to_vec(&frame).unwrap();
        assert!(expected.len() > 512 * 1024);
        let (outgoing, measured) =
            chunks::split_measured(frame.clone(), expected.len() + 1).unwrap();
        assert!(matches!(outgoing, chunks::Outgoing::Single(row) if row == frame));
        assert_eq!(measured, Some(expected.len()));
        expected.push(b'\n');

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let transport = ModuleTransport::new(1, Capture(bytes.clone()), expected.len(), true);
        transport.write(frame.clone()).unwrap();
        assert_eq!(&*bytes.lock().unwrap(), &expected);
        let mut input = FrameReader::new(Cursor::new(expected), 8 << 20);
        assert_eq!(input.read().unwrap(), Some(frame.clone()));
        assert!(input.read().unwrap().is_none());

        // Without an RPC id the splitter cannot emit multipart data. It
        // may still measure a single payload; that measurement doesn't
        // authorize writing a frame with no room for its newline.
        let mut unsplittable = frame;
        unsplittable.as_object_mut().unwrap().remove("id");
        let payload = serde_json::to_vec(&unsplittable).unwrap().len();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let transport = ModuleTransport::new(1, Capture(bytes.clone()), payload, true);
        let error = transport.write(unsplittable).unwrap_err();
        assert_eq!(
            error.to_string(),
            "worker output frame exceeded its configured byte budget"
        );
        assert_eq!(
            error
                .downcast_ref::<serde_json::Error>()
                .unwrap()
                .io_error_kind(),
            Some(std::io::ErrorKind::Other)
        );
        assert!(bytes.lock().unwrap().is_empty());
        let next = json!({"jsonrpc":"2.0","id":"h:1:8","result":null});
        let mut expected = serde_json::to_vec(&next).unwrap();
        expected.push(b'\n');
        transport.write(next).unwrap();
        assert_eq!(&*bytes.lock().unwrap(), &expected);
    }

    #[test]
    fn single_frames_preserve_escaped_wire_and_exact_byte_admission() {
        let empty_frame = json!({"jsonrpc":"2.0","id":"h:1:7","result":""});
        let overhead = serde_json::to_vec(&empty_frame).unwrap().len();

        for chunks in [false, true] {
            for payload in [
                "é界🦀\\\r\n\t\0".repeat(128),
                "z".repeat(4095 - overhead),
                "z".repeat(4096 - overhead),
                "z".repeat(4097 - overhead),
                "file line".repeat(4000),
            ] {
                let frame = json!({"jsonrpc":"2.0","id":"h:1:7","result":payload});
                let rejected = json!({"jsonrpc":"2.0","id":"h:1:7","result":payload + "x"});
                let mut expected = serde_json::to_vec(&frame).unwrap();
                expected.push(b'\n');

                let bytes = Arc::new(Mutex::new(Vec::new()));
                let transport =
                    ModuleTransport::new(1, Capture(bytes.clone()), expected.len(), chunks);
                assert!(
                    transport
                        .write(rejected)
                        .unwrap_err()
                        .to_string()
                        .contains("worker output frame exceeded its configured byte budget")
                );
                assert!(bytes.lock().unwrap().is_empty());
                transport.write(frame).unwrap();
                assert_eq!(&*bytes.lock().unwrap(), &expected);
            }
        }
    }
}
