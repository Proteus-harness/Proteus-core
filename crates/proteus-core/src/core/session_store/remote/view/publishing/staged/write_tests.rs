use super::super::super::text_rows::CompactTextRow;
use super::*;
use proteus_contracts::{
    domain::MessageId,
    model_standard::{MessagePhase, MessageRole},
};

#[test]
fn streaming_row_keeps_exact_wire_hash_and_remaining_budget() {
    let row = "large transcript \t\n🦀 \\".repeat(48_000);
    let expected = serde_json::to_vec(&row).unwrap();
    let mut exact = Vec::new();
    let (len, checksum) = write_large_row(&mut exact, &row, expected.len()).unwrap();
    assert_eq!(exact, expected);
    assert_eq!(len, exact.len());
    assert_eq!(checksum.as_ref(), digest(&SHA256, &exact).as_ref());

    for cap in [0, 512, expected.len() - 1] {
        let mut body = Vec::new();
        assert!(write_large_row(&mut body, &row, cap).is_none());
        assert!(body.len() <= cap);
        assert!(expected.starts_with(&body));
    }
}

#[test]
fn staged_large_compact_text_is_readable_next_to_small_rows() {
    let expected = [
        "earlier".to_owned(),
        "é\t\nquoted \\\" 🦀 ".repeat(40_000),
        "later".to_owned(),
    ];
    assert!(expected[1].len() >= STREAM_TEXT_BYTES);
    let rows = DisplayRows::Text(
        expected
            .iter()
            .enumerate()
            .map(|(n, text)| CompactTextRow {
                message_id: MessageId::from_u128((n + 1) as u128),
                timestamp_ms: -(n as i64),
                phase: (n == 1).then_some(MessagePhase::FinalAnswer),
                role: if n == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                },
                text: text.clone().into(),
            })
            .collect(),
    );
    let stage = Staged::write(&rows).unwrap();
    for (i, expected) in expected.iter().enumerate() {
        let actual = stage.read(i).unwrap();
        assert_eq!(&actual.text, expected);
        let wire = serde_json::to_vec(&actual).unwrap();
        let (location, checksum) = &stage.offsets[i];
        let (start, bytes) = location.coordinates();
        assert_eq!(bytes, wire.len());
        assert_eq!(checksum.as_ref(), digest(&SHA256, &wire).as_ref());
        if i > 0 {
            let (previous_start, previous_bytes) = stage.offsets[i - 1].0.coordinates();
            assert_eq!(start, previous_start + previous_bytes);
        }
    }
    assert_eq!(stage.users, [0]);
}

#[test]
fn streaming_row_counts_only_accepted_bytes_through_short_writes() {
    struct ShortWrite(Vec<u8>);
    impl Write for ShortWrite {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let next = bytes.len().min(257);
            self.0.extend_from_slice(&bytes[..next]);
            Ok(next)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let row = "tool output quoted \t 🦀".repeat(40_000);
    let expected = serde_json::to_vec(&row).unwrap();
    let mut file = ShortWrite(Vec::new());
    let (len, checksum) = write_large_row(&mut file, &row, expected.len()).unwrap();
    assert_eq!(file.0, expected);
    assert_eq!(len, file.0.len());
    assert_eq!(checksum.as_ref(), digest(&SHA256, &file.0).as_ref());

    let mut limited = ShortWrite(Vec::new());
    let cap = expected.len() - 2;
    assert!(write_large_row(&mut limited, &row, cap).is_none());
    assert!(limited.0.len() <= cap);
    assert!(expected.starts_with(&limited.0));
}

#[test]
fn streaming_row_does_not_return_a_descriptor_after_a_write_failure() {
    struct FailsAfter(Vec<u8>, usize);
    impl Write for FailsAfter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = self.1.min(bytes.len());
            if n == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.0.extend_from_slice(&bytes[..n]);
            self.1 -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let row = "x".repeat(STREAM_TEXT_BYTES + 1);
    let expected = serde_json::to_vec(&row).unwrap();
    let mut file = FailsAfter(Vec::new(), CHUNK_BYTES + 121);
    assert!(write_large_row(&mut file, &row, expected.len()).is_none());
    assert_eq!(file.0, expected[..CHUNK_BYTES + 121]);
}

#[test]
fn pending_prefix_round_trips_and_rejects_damaged_storage() {
    use std::io::{Seek, Write};
    let stage = || {
        let mut prefix = PrefixIdentities::default();
        prefix.history = vec![[7; 32], [8; 32]];
        StagedPrefix::write(prefix).unwrap()
    };
    assert_eq!(stage().read().unwrap().history, [[7; 32], [8; 32]]);
    let mut changed = stage();
    changed.file.rewind().unwrap();
    // A changed fingerprint can still be valid JSON and base64.
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut changed.file, &mut data).unwrap();
    let offset = data.windows(5).position(|part| part == b"BwcHB").unwrap();
    data[offset] = b'C';
    assert!(serde_json::from_slice::<serde_json::Value>(&data).is_ok());
    changed.file.rewind().unwrap();
    changed.file.write_all(&data).unwrap();
    assert!(changed.read().is_none());
    let short = stage();
    short.file.set_len(short.bytes as u64 - 1).unwrap();
    assert!(short.read().is_none());
    let mut long = stage();
    long.file.write_all(b" ").unwrap();
    assert!(long.read().is_none());
}

#[test]
fn staged_location_represents_the_full_checked_file_budget() {
    for (start, bytes) in [
        (0, MAX_STAGE_BYTES),
        (MAX_STAGE_BYTES - 1, 1),
        (MAX_STAGE_BYTES, 0),
    ] {
        assert_eq!(
            RowLocation::within_stage_budget(start, bytes).coordinates(),
            (start, bytes),
        );
    }
}
