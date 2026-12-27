use super::*;
use crate::model_standard::{ContentPart, MessageRole};
use serde_json::json;

fn call_history(calls: &[ToolCall]) -> Vec<CanonicalMessage> {
    vec![CanonicalMessage::new(
        MessageRole::Assistant,
        calls
            .iter()
            .cloned()
            .map(|call| ContentPart::ToolCall { call })
            .collect(),
    )]
}

fn capture_error(history: &[CanonicalMessage], bindings: &[WorkflowToolResultBinding]) -> String {
    HistoryCapture::new(history, bindings)
        .unwrap_err()
        .to_string()
}

#[test]
fn history_lookup_retains_missing_ambiguous_and_result_checks() {
    let call = ToolCall::new("bound", "probe", json!({}));
    let binding = WorkflowToolResultBinding::new(call.clone());
    let mut history = call_history(std::slice::from_ref(&call));
    let result = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok(call.id.clone(), "recorded"),
        }],
    );
    assert_eq!(
        capture_error(
            std::slice::from_ref(&result),
            std::slice::from_ref(&binding)
        ),
        "checkpoint binding bound has no history call"
    );
    history.push(result);
    assert_eq!(
        capture_error(&history, std::slice::from_ref(&binding)),
        "checkpoint binding already has a history result"
    );
    // A duplicate in a different message must not be overwritten by the index;
    // ambiguity still takes precedence over an already-present result.
    history.extend(call_history(&[ToolCall::new(
        "bound",
        "other",
        json!({"x": 1}),
    )]));
    assert_eq!(
        capture_error(&history, std::slice::from_ref(&binding)),
        "checkpoint binding has ambiguous history call"
    );
    // More than one byte of duplicates must still report ambiguity.
    let repeated = call_history(&vec![call; 257]);
    assert_eq!(
        capture_error(&repeated, std::slice::from_ref(&binding)),
        "checkpoint binding has ambiguous history call"
    );

    let unrelated = ToolCall::new("unbound", "probe", json!({}));
    let mut unrelated_history = call_history(&[unrelated.clone(), unrelated]);
    unrelated_history.push(CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok("unbound".into(), "not selected"),
        }],
    ));
    unrelated_history.extend(call_history(std::slice::from_ref(&binding.execution_call)));
    assert!(HistoryCapture::new(&unrelated_history, &[binding]).is_ok());
    assert!(HistoryCapture::new(&history, &[]).is_ok());
}

#[test]
fn binding_validation_keeps_precedence_and_reserved_identity_checks() {
    let calls = [
        ToolCall::new("a", "probe", json!({})),
        ToolCall::new("b", "probe", json!({})),
    ];
    let history = call_history(&calls);
    let bindings = calls.map(WorkflowToolResultBinding::new);
    let mut changed = bindings[0].clone();
    changed.execution_call.id = "different".into();
    changed.message_id = history[0].id;
    assert_eq!(
        capture_error(&history, &[changed]),
        "checkpoint execution call id disagrees with history binding"
    );
    assert_eq!(
        capture_error(&history, &[bindings[0].clone(), bindings[0].clone()]),
        "duplicate checkpoint tool binding a"
    );
    for collide_message in [false, true] {
        let mut changed = bindings.clone();
        if collide_message {
            changed[1].message_id = changed[0].message_id;
        } else {
            changed[1].part_id = changed[0].part_id;
        }
        assert_eq!(
            capture_error(&history, &changed),
            "checkpoint result identities are not unique"
        );
        let mut changed = bindings[0].clone();
        if collide_message {
            changed.message_id = history[0].id;
        } else {
            changed.part_id = history[0].parts[0].part_id;
        }
        // Identity validation precedes even a missing history call.
        changed.call_id = "missing".into();
        changed.execution_call.id = changed.call_id.clone();
        assert_eq!(
            capture_error(&history, &[changed]),
            "checkpoint result identities are not unique"
        );
    }
    let missing = WorkflowToolResultBinding::new(ToolCall::new("missing", "probe", json!({})));
    assert_eq!(
        capture_error(
            &history,
            &[missing, bindings[0].clone(), bindings[0].clone()]
        ),
        "checkpoint binding missing has no history call"
    );
}

#[test]
fn execution_binding_is_exact_but_does_not_replace_the_model_call() {
    let model_call = ToolCall::new("a", "shell", json!({"command": "apply_patch"}));
    let execution_call = ToolCall::new("a", "apply_patch", json!({"patch": "..."}))
        .with_raw_arguments("original execution arguments");
    let history = call_history(std::slice::from_ref(&model_call));
    let binding = WorkflowToolResultBinding::new(execution_call.clone());
    let capture = HistoryCapture::new(&history, std::slice::from_ref(&binding)).unwrap();
    capture.validate_call(&execution_call).unwrap();
    assert!(capture.validate_call(&model_call).is_err());
    // Reused call IDs still require the complete binding, including execution
    // payload and both reserved IDs, even on either early-return path.
    let mut changes = vec![binding.clone(); 3];
    changes[0].execution_call.raw_arguments = None;
    changes[1].message_id = crate::domain::new_message_id();
    changes[2].part_id = crate::domain::new_part_id();
    for changed in changes {
        for compacted in [false, true] {
            assert_eq!(
                capture
                    .rebase(
                        &history,
                        &history,
                        std::slice::from_ref(&changed),
                        compacted
                    )
                    .unwrap_err()
                    .to_string(),
                "checkpoint changed a pending tool result binding"
            );
        }
    }
}

#[test]
fn rebase_preserves_partial_ack_and_reordered_pending_bindings() {
    let calls = [
        ToolCall::new("a", "probe", json!({})),
        ToolCall::new("b", "probe", json!({})),
        ToolCall::new("c", "probe", json!({})),
    ];
    let prefix = call_history(&calls);
    let bindings = calls.map(WorkflowToolResultBinding::new);
    let mut capture = HistoryCapture::new(&prefix, &bindings).unwrap();
    let mut current = prefix.clone();
    for id in ["c", "a", "b"] {
        capture
            .record(
                &mut current,
                &ToolResult::ok(id.into(), format!("result {id}")),
            )
            .unwrap();
    }
    let mut proposed = prefix;
    proposed.push(current[1].clone());
    proposed.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "more model output",
    ));
    let pending = [bindings[2].clone(), bindings[1].clone()];
    let (_, rebased) = capture
        .rebase(&current, &proposed, &pending, false)
        .unwrap();
    // Room for two carried results, not a second copy of the prefix.
    assert_eq!(rebased.capacity(), rebased.len());
    assert_eq!(&rebased[..proposed.len()], &proposed);
    assert_eq!(
        &rebased[proposed.len()..],
        &[current[3].clone(), current[2].clone()]
    );
}

#[test]
fn rebase_message_index_keeps_the_first_equal_id_not_the_last() {
    let call = ToolCall::new("a", "probe", json!({}));
    let prefix = call_history(std::slice::from_ref(&call));
    let binding = WorkflowToolResultBinding::new(call);
    let mut capture = HistoryCapture::new(&prefix, &[binding]).unwrap();
    let mut current = prefix.clone();
    capture
        .record(&mut current, &ToolResult::ok("a".into(), "exact result"))
        .unwrap();
    let exact = current[1].clone();
    let mut changed = exact.clone();
    changed.parts[0].payload = ContentPart::Text {
        text: "changed".into(),
    };
    let mut proposed = prefix;
    // Force suffix rebasing rather than the starts_with(current) fast path.
    proposed.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "new prefix item",
    ));
    proposed.extend([exact.clone(), changed.clone()]);
    let (_, rebased) = capture.rebase(&current, &proposed, &[], false).unwrap();
    assert_eq!(rebased, proposed);
    let len = proposed.len();
    proposed[len - 2] = changed;
    proposed[len - 1] = exact;
    assert_eq!(
        capture
            .rebase(&current, &proposed, &[], false)
            .unwrap_err()
            .to_string(),
        "checkpoint changed a committed tool result"
    );
}

#[test]
fn rebase_checks_the_immutable_boundary_before_carrying_a_late_result() {
    use crate::model_standard::HistoryPages;

    let call = ToolCall::new("a", "read_file", json!({"path": "test.txt"}));
    let binding = [WorkflowToolResultBinding::new(call.clone())];
    let mut prefix: Vec<_> = (0..257)
        .map(|n| CanonicalMessage::text(MessageRole::Assistant, n.to_string()))
        .collect();
    prefix.extend(call_history(&[call]));
    let mut capture = HistoryCapture::new(&prefix, &binding).unwrap();
    let mut current = prefix.clone();
    capture
        .record(
            &mut current,
            &ToolResult::ok("a".into(), "x".repeat((2 << 20) + 1)),
        )
        .unwrap();
    HistoryPages::default().evict(&mut current).unwrap();
    assert!(current.last().unwrap().parts.is_cold());

    // A shorter proposal verifies the prefix directly. A same-length proposal
    // with a mismatch exactly at the boundary can carry the same original result.
    for extended in [false, true] {
        let mut proposal = prefix.clone();
        if extended {
            proposal.push(CanonicalMessage::text(MessageRole::Assistant, "later"));
        }
        let (_, committed) = capture
            .rebase(&current, &proposal, &binding, false)
            .unwrap();
        assert_eq!(&committed[..proposal.len()], &proposal);
        assert_eq!(committed.last().unwrap(), current.last().unwrap());
        assert!(committed.last().unwrap().parts.is_cold());

        // Equal IDs do not excuse altered content immediately before the boundary.
        proposal[prefix.len() - 1].name = Some("invalid edit".into());
        assert_eq!(
            capture
                .rebase(&current, &proposal, &binding, false)
                .unwrap_err()
                .to_string(),
            "checkpoint discarded committed history without a new compaction"
        );
        assert!(current.last().unwrap().parts.is_cold());
    }
}

#[test]
fn rebasing_preserves_exact_results_and_bindings_in_call_order() {
    let calls = [
        ToolCall::new("a", "probe", json!({})),
        ToolCall::new("b", "probe", json!({})),
    ];
    let mut prefix = vec![CanonicalMessage::new(
        MessageRole::Assistant,
        calls
            .iter()
            .cloned()
            .map(|call| ContentPart::ToolCall { call })
            .collect(),
    )];
    let bindings = calls
        .into_iter()
        .map(WorkflowToolResultBinding::new)
        .collect::<Vec<_>>();
    let mut capture = HistoryCapture::new(&prefix, &bindings).unwrap();
    let mut history = prefix.clone();
    let results = [
        ToolResult::ok("a".into(), "first"),
        ToolResult::ok("b".into(), "second"),
    ];
    capture.record(&mut history, &results[1]).unwrap();
    capture.record(&mut history, &results[0]).unwrap();
    prefix.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "later model item",
    ));
    let (capture, rebased) = capture.rebase(&history, &prefix, &bindings, false).unwrap();
    assert_eq!(&rebased[..prefix.len()], &prefix);
    assert_eq!(
        &rebased[prefix.len()..],
        &[
            bindings[0].message(results[0].clone()),
            bindings[1].message(results[1].clone())
        ]
    );
    assert!(
        capture
            .rebase(&rebased, &prefix, &bindings[..1], false)
            .is_err()
    );
    let mut changed = bindings.clone();
    changed[0].part_id = crate::domain::new_part_id();
    assert!(capture.rebase(&rebased, &prefix, &changed, false).is_err());
    let (_, drained) = capture.rebase(&rebased, &rebased, &[], false).unwrap();
    assert_eq!(drained, rebased);
    assert!(capture.rebase(&rebased, &[], &[], false).is_err());
}

#[test]
fn late_results_leave_room_for_the_reply_without_doubling_history() {
    let calls = ["a", "b", "c"].map(|id| ToolCall::new(id, "probe", json!({})));
    let mut prefix = call_history(&calls);
    let bindings = calls.map(WorkflowToolResultBinding::new);
    let mut capture = HistoryCapture::new(&prefix, &bindings).unwrap();
    let mut history = prefix.clone();
    capture
        .record(&mut history, &ToolResult::ok("c".into(), "carried"))
        .unwrap();
    prefix.push(CanonicalMessage::text(MessageRole::Assistant, "later"));
    let (mut next, mut rebased) = capture.rebase(&history, &prefix, &bindings, false).unwrap();
    // An unrelated append does not finish either pending call.
    rebased.push(CanonicalMessage::text(MessageRole::User, "other"));
    rebased.shrink_to_fit();
    let final_len = rebased.len() + 3;
    for id in ["b", "a"] {
        assert_eq!(
            next.record_at(&mut rebased, &ToolResult::ok(id.into(), id))
                .unwrap(),
            Some(prefix.len())
        );
        assert_eq!(rebased.capacity(), final_len);
    }
    rebased.push(CanonicalMessage::text(MessageRole::Assistant, "reply"));
    assert_eq!(rebased.len(), final_len);
    assert_eq!(rebased.capacity(), final_len);
    for (message, binding) in rebased[prefix.len()..].iter().zip(&bindings) {
        assert_eq!(message.id, binding.message_id);
    }
}

#[test]
fn rebasing_large_results_does_not_copy_or_pin_the_previous_page() {
    use crate::model_standard::{HistoryPages, PartScope};

    let call = ToolCall::new("file", "read_file", json!({"path": "large.txt"}));
    let mut proposed = call_history(std::slice::from_ref(&call));
    let bindings = [WorkflowToolResultBinding::new(call)];
    let mut capture = HistoryCapture::new(&proposed, &bindings).unwrap();
    let mut current = proposed.clone();
    let result = ToolResult::ok("file".into(), "file line\n".repeat(256 * 1024));
    capture.record(&mut current, &result).unwrap();
    let expected = bindings[0].message(result);
    proposed.push(CanonicalMessage::text(
        MessageRole::Assistant,
        "later model item",
    ));

    let (_, resident) = capture
        .rebase(&current, &proposed, &bindings, false)
        .unwrap();
    assert_eq!(resident.last().unwrap(), &expected);
    let shares_resident = std::ptr::eq(
        current[1].parts.as_slice(),
        resident.last().unwrap().parts.as_slice(),
    );

    HistoryPages::default().evict(&mut current).unwrap();
    assert!(current[1].parts.is_cold());
    let (_, cold) = capture
        .rebase(&current, &proposed, &bindings, false)
        .unwrap();
    let still_cold = current[1].parts.is_cold() && cold.last().unwrap().parts.is_cold();

    let mut wrong_scope = current;
    wrong_scope[1].parts[0].scope = PartScope::Trace;
    assert_eq!(
        capture
            .rebase(&wrong_scope, &proposed, &bindings, false)
            .unwrap_err()
            .to_string(),
        "checkpoint result suffix was changed"
    );
    drop(wrong_scope);
    assert_eq!(cold.last().unwrap(), &expected);
    eprintln!("shared_resident={shares_resident} stays_cold={still_cold}");
    assert!(shares_resident);
    assert!(still_cold);
}

#[test]
fn rebase_keeps_the_existing_lookup_for_a_different_raw_result_id() {
    let calls = ["a", "b"].map(|id| ToolCall::new(id, "probe", json!({})));
    let mut proposed = call_history(&calls);
    let bindings = calls.map(WorkflowToolResultBinding::new);
    let mut capture = HistoryCapture::new(&proposed, &bindings).unwrap();
    let mut current = proposed.clone();
    capture
        .record(&mut current, &ToolResult::ok("a".into(), "result"))
        .unwrap();
    let ContentPart::ToolResult { result } = &mut current[1].parts[0].payload else {
        unreachable!()
    };
    result.call_id = "b".into();
    let expected = bindings[1].message(result.clone());
    proposed.push(CanonicalMessage::text(MessageRole::Assistant, "later"));

    let (_, rebased) = capture
        .rebase(&current, &proposed, &bindings, false)
        .unwrap();
    assert_eq!(rebased.last().unwrap(), &expected);
}

#[test]
fn owned_extension_retains_its_buffer_and_rejects_a_changed_prefix() {
    let current = vec![CanonicalMessage::text(MessageRole::User, "original")];
    let capture = HistoryCapture::new(&current, &[]).unwrap();
    let mut proposed = current.clone();
    proposed.push(CanonicalMessage::text(MessageRole::Assistant, "new"));
    let buffer = proposed.as_ptr();
    let (_, mut rebased) = capture
        .rebase_proposal(&current, std::borrow::Cow::Owned(proposed), &[], false)
        .unwrap();
    assert_eq!(buffer, rebased.as_ptr());
    rebased[0] = CanonicalMessage::text(MessageRole::User, "replacement");
    assert!(
        capture
            .rebase_proposal(&current, std::borrow::Cow::Owned(rebased), &[], false)
            .is_err()
    );
}

#[test]
fn wide_history_capture_rebuilds_order_index_after_wire_roundtrip() {
    const COUNT: usize = 256;
    let calls: Vec<_> = (0..COUNT)
        .map(|i| ToolCall::new(format!("call-{i}"), "read", json!({"row": i})))
        .collect();
    let bindings: Vec<_> = calls
        .iter()
        .cloned()
        .map(WorkflowToolResultBinding::new)
        .collect();
    let mut history = call_history(&calls);
    let mut capture = HistoryCapture::new(&history, &bindings).unwrap();
    for i in (0..COUNT).step_by(2).rev() {
        capture.validate_call(&calls[i]).unwrap();
        capture
            .record(&mut history, &ToolResult::ok(calls[i].id.clone(), "result"))
            .unwrap();
    }
    let wire = serde_json::to_value(&capture).unwrap();
    assert!(wire.get("lookup").is_none());
    assert_eq!(wire.as_object().unwrap().len(), 2);
    let mut capture: HistoryCapture = serde_json::from_value(wire).unwrap();
    for i in (1..COUNT).step_by(2).rev() {
        assert!(capture.contains_call(&calls[i].id));
        assert_eq!(
            capture
                .record_at(&mut history, &ToolResult::ok(calls[i].id.clone(), "result"))
                .unwrap(),
            Some(1 + (i + 1) / 2)
        );
    }
    assert_eq!(
        history[1..].iter().map(|row| row.id).collect::<Vec<_>>(),
        bindings
            .iter()
            .map(|binding| binding.message_id)
            .collect::<Vec<_>>()
    );
    assert!(
        capture
            .record(
                &mut history,
                &ToolResult::ok(calls[0].id.clone(), "duplicate")
            )
            .is_err()
    );
    assert_eq!(history.len(), COUNT + 1);
}

#[test]
fn single_binding_extension_checks_cold_prefix_and_appended_call() {
    use crate::model_standard::HistoryPages;

    let old_id = "finished-file";
    let original = ToolCall::new(old_id, "read_file", json!({"path":"fixture.txt"}));
    let old_result = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok(old_id.into(), "stored text\n".repeat(256 * 1024)),
        }],
    );
    let part = old_result.parts[0].part_id;
    let mut history = vec![old_result];
    HistoryPages::default().evict(&mut history).unwrap();
    assert!(history[0].parts.is_cold());

    let added = ToolCall::new("new-file", "read_file", json!({"path":"fresh.txt"}));
    let appended = call_history(std::slice::from_ref(&added));
    let binding = WorkflowToolResultBinding::new(added);
    let previous = HistoryCapture::new(&history, &[]).unwrap();
    let mut capture = previous
        .rebase_extension(&history, &appended, std::slice::from_ref(&binding))
        .unwrap();
    let mut updated = history.clone();
    updated.extend_from_slice(&appended);
    let result = ToolResult::ok(binding.call_id.clone(), "new result");
    assert!(capture.record(&mut updated, &result).unwrap());
    assert_eq!(updated[2], binding.message(result));

    let mut collision = binding.clone();
    collision.part_id = part;
    assert_eq!(
        previous
            .rebase_extension(&history, &appended, &[collision])
            .unwrap_err()
            .to_string(),
        "checkpoint result identities are not unique"
    );
    let reused = WorkflowToolResultBinding::new(original.clone());
    let appended = call_history(std::slice::from_ref(&original));
    assert_eq!(
        previous
            .rebase_extension(&history, &appended, &[reused])
            .unwrap_err()
            .to_string(),
        "checkpoint binding already has a history result"
    );
    assert!(history[0].parts.is_cold());
}

#[test]
fn two_binding_extension_checks_cold_witnesses_and_keeps_result_order() {
    let calls = [
        ToolCall::new("left", "read_file", json!({"path":"left.txt"})),
        ToolCall::new("right", "read_file", json!({"path":"right.txt"})),
    ];
    let mut history = vec![CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok(calls[0].id.clone(), "previous output\n".repeat(256 * 1024)),
        }],
    )];
    crate::model_standard::HistoryPages::default()
        .evict(&mut history)
        .unwrap();
    assert!(history[0].parts.is_cold());

    let previous = HistoryCapture::new(&history, &[]).unwrap();
    let appended = call_history(&calls);
    let bindings = calls.clone().map(WorkflowToolResultBinding::new);
    assert_eq!(
        previous
            .rebase_extension(&history, &appended, &bindings)
            .unwrap_err()
            .to_string(),
        "checkpoint binding already has a history result"
    );

    let fresh = ToolCall::new("new-left", "read_file", json!({"path":"left.txt"}));
    let appended = call_history(&[fresh.clone(), calls[1].clone()]);
    let bindings = [WorkflowToolResultBinding::new(fresh), bindings[1].clone()];
    let mut capture = previous
        .rebase_extension(&history, &appended, &bindings)
        .unwrap();
    let mut updated = history.clone();
    updated.extend_from_slice(&appended);
    let first = ToolResult::ok(bindings[0].call_id.clone(), "left payload");
    let second = ToolResult::ok(bindings[1].call_id.clone(), "right payload");
    assert!(capture.record(&mut updated, &second).unwrap());
    assert!(capture.record(&mut updated, &first).unwrap());
    assert_eq!(updated[2], bindings[0].message(first));
    assert_eq!(updated[3], bindings[1].message(second));
    assert!(history[0].parts.is_cold());
}

#[test]
fn rebase_two_settled_results_preserves_first_match_and_pending_order() {
    let a = ToolCall::new("a", "probe", json!({}));
    let b = ToolCall::new("b", "probe", json!({}));
    let calls = [a, b];
    let bindings = calls.clone().map(WorkflowToolResultBinding::new);
    let prefix = call_history(&calls);
    let mut capture = HistoryCapture::new(&prefix, &bindings).unwrap();
    let mut current = prefix.clone();
    for id in ["b", "a"] {
        capture
            .record(&mut current, &ToolResult::ok(id.into(), id))
            .unwrap();
    }
    let [first, second] = &current[prefix.len()..] else {
        panic!("both calls settled");
    };
    let next = CanonicalMessage::text(MessageRole::Assistant, "next model item");
    let mut partial = prefix.clone();
    partial.extend([next.clone(), second.clone()]);
    let (_, rebased) = capture
        .rebase(&current, &partial, &bindings[..1], false)
        .unwrap();
    assert_eq!(&rebased[..partial.len()], &partial);
    assert_eq!(rebased.last(), Some(first));

    let mut edited = first.clone();
    edited.parts[0].payload = ContentPart::Text {
        text: "not the captured result".into(),
    };
    let mut both = prefix;
    both.extend([next, second.clone(), first.clone(), edited.clone()]);
    let (_, rebased) = capture.rebase(&current, &both, &[], false).unwrap();
    assert_eq!(rebased, both);
    let end = both.len();
    both[end - 2] = edited;
    both[end - 1] = first.clone();
    assert_eq!(
        capture
            .rebase(&current, &both, &[], false)
            .unwrap_err()
            .to_string(),
        "checkpoint changed a committed tool result"
    );
}
