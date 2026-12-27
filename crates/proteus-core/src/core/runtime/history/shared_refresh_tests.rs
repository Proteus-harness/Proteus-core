use super::*;

fn rows(len: usize) -> Vec<CanonicalMessage> {
    (0..len)
        .map(|i| {
            CanonicalMessage::text(MessageRole::Assistant, format!("reply {i}"))
                .with_metadata(serde_json::json!({"secret": i}))
        })
        .collect()
}

fn redact(rows: &[CanonicalMessage]) -> Vec<CanonicalMessage> {
    crate::core::session_journal::redacted_history(rows).unwrap()
}

#[test]
fn unchanged_durable_checkpoint_preserves_shared_owner() {
    let mut history = Arc::new(rows(128));
    let reader = history.clone();

    refresh_committed_history(&mut history, redact(&reader)).unwrap();

    assert!(Arc::ptr_eq(&history, &reader));
    assert_eq!(history[14].metadata["secret"], 14);
}

#[test]
fn shared_append_reuses_durable_slots_without_changing_reader() {
    let mut history = Arc::new(rows(65));
    let reader = history.clone();
    let mut durable = redact(&reader);
    durable[50].name = Some("journal correction".into());
    durable.push(CanonicalMessage::text(MessageRole::User, "another request"));
    let allocation = durable.as_ptr();

    refresh_committed_history(&mut history, durable).unwrap();

    assert_eq!(history.as_ptr(), allocation);
    assert_eq!(history.len(), 66);
    assert_eq!(history[50].name.as_deref(), Some("journal correction"));
    assert_eq!(history[32].parts.as_ptr(), reader[32].parts.as_ptr());
    assert_eq!(history[32].metadata["secret"], 32);
    assert_eq!(reader.len(), 65);
    assert!(reader[50].name.is_none());
}

#[test]
fn shared_reordered_checkpoints_keep_only_matching_live_rows() {
    for taken in [3, 17, 129] {
        let mut initial = rows(129);
        let mut duplicate = initial[4].clone();
        duplicate.metadata = serde_json::json!({"secret": "last owner"}).into();
        initial.push(duplicate);
        let mut history = Arc::new(initial);
        let reader = history.clone();
        let mut durable = redact(&reader[..taken]);
        durable.reverse();
        let mut changed = redact(&reader[4..5]).pop().unwrap();
        changed.name = Some("journal edit".into());
        durable.push(changed.clone());
        let same = redact(&reader[4..5]).pop().unwrap();
        durable.extend([same.clone(), same]);
        let allocation = durable.as_ptr();

        refresh_committed_history(&mut history, durable).unwrap();

        assert_eq!(history.as_ptr(), allocation);
        assert_eq!(history[taken], changed);
        assert_eq!(history[taken + 1], reader[129]);
        assert_eq!(history[taken + 2], reader[129]);
        assert_eq!(reader[4].metadata["secret"], 4);
        assert_eq!(reader[129].metadata["secret"], "last owner");
    }
}

#[cfg(unix)]
#[test]
fn failed_redaction_keeps_shared_owner_for_append_and_replacement() {
    use crate::model_standard::ContentPart;
    use std::os::unix::ffi::OsStringExt;

    let mut initial = rows(65);
    let mut durable = redact(&initial);
    durable[0].name = Some("journal edit that must not be installed".into());
    initial.last_mut().unwrap().parts[0].payload = ContentPart::FileRef {
        path: std::ffi::OsString::from_vec(vec![0xff]).into(),
        content: None,
    };
    let mut history = Arc::new(initial);
    let reader = history.clone();
    let shortened = durable[..2].to_vec();

    for candidate in [durable, shortened] {
        assert!(refresh_committed_history(&mut history, candidate).is_err());
        assert!(Arc::ptr_eq(&history, &reader));
        assert!(history[0].name.is_none());
    }
}
