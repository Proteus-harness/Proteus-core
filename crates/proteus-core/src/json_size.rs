//! Compact JSON byte length without retaining an encoded copy. A rejected value
//! never yields a partial count.
use std::io::Write;

use serde::Serialize;

pub(crate) fn encoded_len(value: &impl Serialize, limit: usize) -> Option<usize> {
    count(value, limit).ok()
}

pub(crate) fn exact_encoded_len(value: &impl Serialize) -> serde_json::Result<usize> {
    count(value, usize::MAX)
}

fn count(value: &impl Serialize, limit: usize) -> serde_json::Result<usize> {
    struct Counter {
        used: usize,
        limit: usize,
    }
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.used) {
                return Err(std::io::Error::other("encoded JSON exceeds byte budget"));
            }
            self.used += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { used: 0, limit };
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_count_preserves_serialization_errors() {
        struct Reject;
        impl Serialize for Reject {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("fixture rejects serialization"))
            }
        }

        let value = ("prefix before error", Reject);
        let expected = serde_json::to_vec(&value).unwrap_err();
        let actual = exact_encoded_len(&value).unwrap_err();
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(actual.classify(), expected.classify());
        assert_eq!(encoded_len(&value, usize::MAX), None);
    }

    #[test]
    fn limit_is_inclusive_and_counts_escaped_utf8_bytes() {
        for value in [json!(null), json!({"ключ": ["\n\t\0\\\"", "🦀", -1.5]})] {
            let bytes = serde_json::to_vec(&value).unwrap().len();
            assert_eq!(exact_encoded_len(&value).unwrap(), bytes);
            assert_eq!(encoded_len(&value, bytes), Some(bytes));
            assert_eq!(encoded_len(&value, bytes - 1), None);
        }
    }
}
