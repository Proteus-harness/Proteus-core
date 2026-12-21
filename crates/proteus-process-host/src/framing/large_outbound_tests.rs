use super::*;
use serde_json::json;
use std::io;

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    largest_write: usize,
    flushes: usize,
}
impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.largest_write = self.largest_write.max(bytes.len());
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn large_escaped_outbound_frame_keeps_wire_without_whole_body_write() {
    let framing = NewlineJsonFraming::default();
    let value = json!({"result": "quoted \"\n\tПривет🦀".repeat(32_768)});
    let mut expected = serde_json::to_vec(&value).unwrap();
    let bytes = expected.len();
    expected.push(b'\n');
    let mut writer = Capture::default();
    framing
        .write_frame_with_capacity_hint(&mut writer, &value, bytes)
        .unwrap();
    assert!(writer.bytes == expected, "compact wire changed");
    assert_eq!(writer.flushes, 1);
    eprintln!(
        "largest sink write for {} encoded bytes: {}",
        bytes, writer.largest_write
    );
    assert!(
        writer.largest_write <= 16 * 1024,
        "offered the entire encoded temporary to the sink"
    );
}

#[test]
fn large_outbound_failure_is_not_retried_during_drop() {
    struct FailsOnce {
        writes: usize,
    }
    impl Write for FailsOnce {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            if self.writes == 1 {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "ordinary pipe closed",
                ))
            } else {
                Ok(bytes.len())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            panic!("do not flush after a failed write");
        }
    }
    let mut writer = FailsOnce { writes: 0 };
    let value = json!("\n".repeat(65_536));
    let bytes = crate::compact_size::compact_json_len(&value).unwrap();
    let error = NewlineJsonFraming::default()
        .write_frame_with_capacity_hint(&mut writer, &value, bytes)
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(writer.writes, 1);
}

#[test]
fn the_hint_changes_strategy_not_frame_bytes() {
    let value = json!({"result":"quoted\\\t\nЖ🦀", "sequence":7});
    let framing = NewlineJsonFraming::default();
    let mut expected = Vec::new();
    framing.write_frame(&mut expected, &value).unwrap();
    let mut actual = Capture::default();
    framing
        .write_frame_with_capacity_hint(&mut actual, &value, 64 * 1024)
        .unwrap();
    assert_eq!(actual.bytes, expected);
    assert_eq!(actual.flushes, 1);
}
