//! Shared opening format for projected Workflow and BeforeContext histories.
//! Keep visible messages in place; only contiguous body-free references are paged.
use crate::model_standard::{CanonicalMessage as Row, MessagePhase, MessageRole};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

const PAGE: usize = 256;

fn write_label(page: &mut Vec<u8>, label: Option<&str>) {
    let len = label.map_or(u32::MAX, |s| s.len() as u32);
    page.extend_from_slice(&len.to_le_bytes());
    if let Some(text) = label {
        page.extend_from_slice(text.as_bytes());
    }
}

fn flush(page: &mut Vec<u8>, out: &mut Vec<Value>) {
    if !page.is_empty() {
        out.push(Value::String(STANDARD.encode(&*page)));
        page.clear();
    }
}

/// Call after `history_runs::eligible` has validated roles, lengths and digests.
pub(super) fn encode_rows(rows: &[Row]) -> serde_json::Result<Value> {
    let mut out = Vec::new();
    let mut page = Vec::with_capacity(rows.len().min(PAGE) * 72);
    let mut count = 0;
    for row in rows {
        let Some(digest) = row.metadata.history_ref_digest() else {
            flush(&mut page, &mut out);
            count = 0;
            out.push(serde_json::to_value(row)?);
            continue;
        };
        if count == PAGE {
            flush(&mut page, &mut out);
            count = 0;
        }
        page.extend_from_slice(row.id.as_bytes());
        page.push(match row.role {
            MessageRole::Assistant => 0,
            MessageRole::Tool => 1,
            _ => unreachable!("eligible refs only"),
        });
        page.push(match row.phase {
            None => 0,
            Some(MessagePhase::Commentary) => 1,
            Some(MessagePhase::FinalAnswer) => 2,
        });
        page.extend_from_slice(digest);
        write_label(&mut page, row.name.as_deref());
        write_label(&mut page, row.tool_call_id.as_deref());
        count += 1;
    }
    flush(&mut page, &mut out);
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_adapters::history_runs;
    use proteus_contracts::contracts::HISTORY_REF_KEY;

    #[test]
    fn indexed_opening_keeps_visible_positions_and_page_boundaries() {
        let mut stub = Row::new(MessageRole::Tool, vec![])
            .with_id(crate::domain::MessageId::from_bytes([7; 16]))
            .with_tool_call_id("🦀".into());
        stub.phase = Some(MessagePhase::FinalAnswer);
        stub.metadata = serde_json::json!({(HISTORY_REF_KEY):"ab".repeat(32)}).into();
        let mut rows = vec![stub; PAGE + 2];
        let user = Row::text(MessageRole::User, "не архивировать");
        rows.insert(PAGE + 1, user.clone());
        assert!(history_runs::eligible(&rows));
        let wire = encode_rows(&rows).unwrap();
        let mut record = vec![7; 16];
        record.extend([1, 2]);
        record.extend([0xab; 32]);
        record.extend(u32::MAX.to_le_bytes());
        record.extend(4u32.to_le_bytes());
        record.extend("🦀".as_bytes());
        assert_eq!(
            wire,
            serde_json::json!([
                STANDARD.encode(record.repeat(PAGE)),
                STANDARD.encode(&record),
                user,
                STANDARD.encode(&record)
            ])
        );
        rows[0].role = MessageRole::User;
        assert!(!history_runs::eligible(&rows));
    }
}
