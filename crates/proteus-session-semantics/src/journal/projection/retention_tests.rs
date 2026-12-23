use super::super::types::{ToolCallRecorded, ToolResultRecorded};
use super::*;
use proteus_contracts::domain::*;

#[test]
fn completed_tool_releases_effect_but_keeps_lifecycle_guards() {
    let execution_id = new_execution_id();
    let result = ToolResult::ok("call".into(), "large effect ".repeat(8192));
    let call = ToolCall::new("call", "exec_command", serde_json::json!({"cmd": "true"}));
    let mut state = JournalValidationState::default();
    state.tool_calls.insert(
        result.call_id.clone(),
        Arc::new(ToolLifecycle {
            call: Some(call.clone().into()),
            owner: Some(ExecutionFactOwner {
                execution_id,
                thread_id: None,
                turn_id: None,
            }),
            resolved: true,
            ..Default::default()
        }),
    );
    let mut record = JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: 1,
        timestamp_ms: 0,
        session_id: new_session_id(),
        execution_id: Some(execution_id),
        thread_id: None,
        turn_id: None,
        entry: JournalEntry::ToolEffectRecorded(ToolResultRecorded {
            result: result.clone(),
        }),
    };
    state.apply(&record).unwrap();
    record.record_id = new_record_id();
    record.entry = JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: result.clone(),
    });
    let mut conflicting = record.clone();
    if let JournalEntry::ToolResultRecorded(tool) = &mut conflicting.entry {
        tool.result.ok = false;
    }
    assert!(state.clone().apply(&conflicting).is_err());
    state.apply(&record).unwrap();
    let lifecycle = state.tool_calls.get(&result.call_id).unwrap();
    assert!(lifecycle.completed && lifecycle.requested().is_none());
    let wire = serde_json::to_value(&lifecycle.call).unwrap();
    let saved = serde_json::from_value::<ToolCall>(wire).unwrap();
    assert_eq!(
        saved,
        ToolCall::new("call", "exec_command", serde_json::Value::Null)
    );
    assert!(state.pending_tool_effects.is_empty());
    record.record_id = new_record_id();
    assert!(
        state
            .clone()
            .apply(&record)
            .unwrap_err()
            .to_string()
            .contains("duplicate tool result")
    );
    // Dropping the arguments must not make this ID look unused.
    let mut reused = record.clone();
    reused.record_id = new_record_id();
    reused.entry = JournalEntry::ToolCallRecorded(ToolCallRecorded {
        call,
        phase: ToolCallRecordPhase::Requested {
            owner: crate::contracts::OperationOwner::Workflow,
        },
    });
    assert!(
        state
            .clone()
            .apply(&reused)
            .unwrap_err()
            .to_string()
            .contains("requested more than once")
    );
    record.record_id = new_record_id();
    record.entry = JournalEntry::ToolEffectRecorded(ToolResultRecorded { result });
    assert!(
        state
            .apply(&record)
            .unwrap_err()
            .to_string()
            .contains("violates its call lifecycle")
    );
}

#[test]
fn known_parts_read_and_write_the_existing_digest_and_exact_values() {
    use proteus_contracts::model_standard::{ContentPart, MessageRole};

    let text = CanonicalMessage::text(MessageRole::User, "body");
    let mut exact = CanonicalMessage::text(MessageRole::Assistant, "draft");
    exact.parts[0].payload = ContentPart::Patch {
        patch: Patch::new("delta"),
    };
    let rows = [text, exact];
    let mut index = IndexMap::default();
    JournalValidationState::validate_part_id_stability(&mut index, &rows).unwrap();
    let encoded = serde_json::to_value(&index).unwrap();
    let old: SharedMap<PartId, part_identity::PartIdentity> =
        serde_json::from_value(encoded).unwrap();
    for row in &rows {
        assert!(old[&row.parts[0].part_id].matches(&row.parts[0]));
    }
    let mut restored = serde_json::from_value(serde_json::to_value(&old).unwrap()).unwrap();
    JournalValidationState::validate_part_id_stability(&mut restored, &rows).unwrap();
    for row in &rows {
        let mut conflict = row.clone();
        conflict.parts[0].scope = PartScope::Trace;
        assert!(
            JournalValidationState::validate_part_id_stability(&mut restored, &[conflict]).is_err()
        );
    }
}
