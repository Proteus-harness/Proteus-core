use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};

use crate::{
    contracts::{WorkflowHistoryUpdate, WorkflowOutput},
    domain::MessageId,
    model_standard::CanonicalMessage,
};

use super::{SteeringDeliveries, SteeringDeliveryRecord};

fn missing_deliveries<'a>(
    messages: impl Iterator<Item = &'a CanonicalMessage>,
    count: usize,
    deliveries: &[SteeringDeliveryRecord],
) -> Option<HashSet<MessageId>> {
    // The index is proportional to deliveries, not the full prompt/history.
    // For a small request or one steering message, keep the allocation-free path.
    if count < 128 || deliveries.len() < 4 {
        return None;
    }
    let mut missing: HashSet<_> = deliveries
        .iter()
        .map(|delivery| delivery.message.id)
        .collect();
    for message in messages {
        if missing.remove(&message.id) && missing.is_empty() {
            break;
        }
    }
    Some(missing)
}

fn already_present<'a>(
    missing: &mut Option<HashSet<MessageId>>,
    id: MessageId,
    mut messages: impl Iterator<Item = &'a CanonicalMessage>,
) -> bool {
    match missing {
        // Once inserted, this identity also suppresses a later duplicate.
        Some(missing) => !missing.remove(&id),
        None => messages.any(|message| message.id == id),
    }
}

type RequestAnchors = HashMap<MessageId, Option<usize>>;

fn request_anchors(
    messages: &[CanonicalMessage],
    deliveries: &[SteeringDeliveryRecord],
    missing: &HashSet<MessageId>,
) -> Option<RequestAnchors> {
    // This index shifts stored offsets after insertions, so reserve it for
    // sparse batches against long requests. A None slot also remembers a
    // missing target that a prior delivery may insert.
    if messages.len() < 256 || missing.len() < 8 || missing.len() > messages.len() / 8 {
        return None;
    }
    let mut anchors: RequestAnchors = deliveries
        .iter()
        .filter(|delivery| missing.contains(&delivery.message.id))
        .filter_map(|delivery| delivery.before_message_id.map(|id| (id, None)))
        .collect();
    if anchors.len() < 8 {
        return None;
    }
    let mut missing = anchors.len();
    for (index, message) in messages.iter().enumerate() {
        if let Some(slot) = anchors.get_mut(&message.id)
            && slot.is_none()
        {
            *slot = Some(index);
            missing -= 1;
            if missing == 0 {
                break;
            }
        }
    }
    Some(anchors)
}

fn update_request_anchors(
    anchors: &mut Option<RequestAnchors>,
    message: MessageId,
    index: usize,
    shifts_offsets: bool,
) {
    if let Some(anchors) = anchors {
        if shifts_offsets {
            for offset in anchors.values_mut().flatten() {
                if *offset >= index {
                    *offset += 1;
                }
            }
        }
        // The caller only inserts an ID absent from the request.
        if let Some(slot) = anchors.get_mut(&message) {
            *slot = Some(index);
        }
    }
}

// A small request replay batch mostly probes unrelated history rows.
// Admit candidates cheaply by one ID byte before exact membership.
fn delivery_id_buckets(
    ids: &HashSet<MessageId>,
    messages: &[CanonicalMessage],
) -> Option<[bool; 256]> {
    if ids.len() > 64 {
        return None;
    }
    let mut buckets = [false; 256];
    for id in ids {
        buckets[id.as_bytes()[15] as usize] = true;
    }
    // A concentrated prefix may make the quick test uninformative. Keep
    // the original membership loop for it rather than add a test per row.
    (!messages
        .iter()
        .take(8)
        .all(|message| buckets[message.id.as_bytes()[15] as usize]))
    .then_some(buckets)
}

fn scan_request_delivery_ids(
    messages: impl Iterator<Item = MessageId>,
    missing: &mut HashSet<MessageId>,
    candidate: impl Fn(MessageId) -> bool,
) {
    for id in messages {
        if candidate(id) && missing.remove(&id) && missing.is_empty() {
            break;
        }
    }
}

#[cold]
#[inline(never)]
fn missing_request_deliveries(
    messages: &[CanonicalMessage],
    deliveries: &[SteeringDeliveryRecord],
) -> HashSet<MessageId> {
    let mut missing: HashSet<_> = deliveries
        .iter()
        .map(|delivery| delivery.message.id)
        .collect();
    if let Some(buckets) = delivery_id_buckets(&missing, messages) {
        let tail = messages.len() - 32;
        // Membership doesn't pick an anchor. Later response lookup still
        // uses the first occurrence in request order.
        let recent_first = messages[..8]
            .iter()
            .chain(messages[tail..].iter().rev())
            .chain(&messages[8..tail])
            .map(|message| message.id);
        scan_request_delivery_ids(recent_first, &mut missing, |id| {
            buckets[id.as_bytes()[15] as usize]
        });
    } else {
        scan_request_delivery_ids(
            messages.iter().map(|message| message.id),
            &mut missing,
            |_| true,
        );
    }
    missing
}

pub(super) fn weave_deliveries_into_request(
    messages: &mut Vec<CanonicalMessage>,
    deliveries: &mut SteeringDeliveries,
) {
    // A group delivered at one model boundary shares its response anchor.
    // On large histories, locate that anchor and already present deliveries
    // in one pass, then shift the suffix at most once. A small weave
    // is faster without allocating or hashing the lookup table.
    if messages.len() >= 4_096
        && deliveries.len() >= 16
        && let Some(first) = deliveries.first()
        && deliveries.iter().all(|delivery| {
            delivery.before_message_id == first.before_message_id
                && Some(delivery.message.id) != first.before_message_id
        })
    {
        let anchor = first.before_message_id;
        weave_one_batch(messages, deliveries, anchor);
        return;
    }
    let mut missing = if messages.len() >= 4_096 && (4..=64).contains(&deliveries.len()) {
        Some(missing_request_deliveries(messages, deliveries))
    } else {
        missing_deliveries(messages.iter(), messages.len(), deliveries)
    };
    let mut anchors = missing
        .as_ref()
        .and_then(|missing| request_anchors(messages, deliveries, missing));
    for index in 0..deliveries.len() {
        let delivery = &deliveries[index];
        if already_present(&mut missing, delivery.message.id, messages.iter()) {
            continue;
        }
        let anchor = delivery
            .before_message_id
            .and_then(|target| match &anchors {
                Some(anchors) => anchors.get(&target).copied().flatten(),
                None => messages.iter().position(|message| message.id == target),
            });
        if let Some(index) = anchor {
            update_request_anchors(&mut anchors, delivery.message.id, index, true);
            messages.insert(index, delivery.message.clone());
        } else {
            // Compaction may remove the old anchor without seeing the injected
            // instruction. Preserve it and await the next response anchor.
            update_request_anchors(&mut anchors, delivery.message.id, messages.len(), false);
            messages.push(delivery.message.clone());
            if !delivery.awaiting_anchor {
                deliveries.make_mut()[index].awaiting_anchor = true;
            }
        }
    }
}

fn weave_one_batch(
    messages: &mut Vec<CanonicalMessage>,
    deliveries: &mut SteeringDeliveries,
    anchor: Option<MessageId>,
) {
    let mut missing: HashSet<_> = deliveries
        .iter()
        .map(|delivery| delivery.message.id)
        .collect();
    let position = match delivery_id_buckets(&missing, messages) {
        Some(buckets) => scan_batch_anchor(messages, &mut missing, anchor, |id| {
            buckets[id.as_bytes()[15] as usize]
        }),
        None => scan_batch_anchor(messages, &mut missing, anchor, |_| true),
    };
    if missing.is_empty() {
        return;
    }
    let mut additions = Vec::with_capacity(missing.len());
    for index in 0..deliveries.len() {
        let delivery = &deliveries[index];
        // Removing here also handles a repeated ID in the delivery list.
        if missing.remove(&delivery.message.id) {
            additions.push(delivery.message.clone());
            if position.is_none() && !delivery.awaiting_anchor {
                deliveries.make_mut()[index].awaiting_anchor = true;
            }
        }
    }
    if let Some(index) = position {
        drop(messages.splice(index..index, additions));
    } else {
        messages.extend(additions);
    }
}

fn scan_batch_anchor(
    messages: &[CanonicalMessage],
    missing: &mut HashSet<MessageId>,
    anchor: Option<MessageId>,
    candidate: impl Fn(MessageId) -> bool,
) -> Option<usize> {
    let mut position = None;
    for (index, message) in messages.iter().enumerate() {
        if position.is_none() && Some(message.id) == anchor {
            position = Some(index);
        }
        if candidate(message.id) && missing.remove(&message.id) && missing.is_empty() {
            break;
        }
    }
    position
}

/// Only core-delivered user messages receive authorization in history validation.
pub(crate) fn weave_deliveries_into_output(
    output: &mut WorkflowOutput,
    deliveries: &[SteeringDeliveryRecord],
) -> Result<HashSet<MessageId>> {
    weave(
        &mut output.new_messages,
        &mut output.history_replacement,
        deliveries,
        false,
    )
}

/// The last delivered instruction can have no response because that call failed.
pub(crate) fn weave_deliveries_into_failed_history(
    history: &mut WorkflowHistoryUpdate,
    deliveries: &[SteeringDeliveryRecord],
) -> Result<HashSet<MessageId>> {
    weave(
        &mut history.new_messages,
        &mut history.history_replacement,
        deliveries,
        true,
    )
}

fn weave(
    new_messages: &mut Vec<CanonicalMessage>,
    history_replacement: &mut Option<Vec<CanonicalMessage>>,
    deliveries: &[SteeringDeliveryRecord],
    allow_pending_tail: bool,
) -> Result<HashSet<MessageId>> {
    let allowed = deliveries
        .iter()
        .map(|delivery| delivery.message.id)
        .collect();
    let count = new_messages.len() + history_replacement.as_ref().map_or(0, Vec::len);
    let mut missing = missing_deliveries(
        new_messages
            .iter()
            .chain(history_replacement.iter().flatten()),
        count,
        deliveries,
    );
    for delivery in deliveries {
        if already_present(
            &mut missing,
            delivery.message.id,
            new_messages
                .iter()
                .chain(history_replacement.iter().flatten()),
        ) {
            continue;
        }
        if let Some(target) = delivery.before_message_id {
            if let Some(index) = new_messages.iter().position(|message| message.id == target) {
                new_messages.insert(index, delivery.message.clone());
                continue;
            }
            if let Some(replacement) = history_replacement.as_mut()
                && let Some(index) = replacement.iter().position(|message| message.id == target)
            {
                replacement.insert(index, delivery.message.clone());
                continue;
            }
        }
        if allow_pending_tail && delivery.awaiting_anchor {
            new_messages.push(delivery.message.clone());
            continue;
        }
        return Err(match delivery.before_message_id {
            Some(target) => anyhow!("workflow output dropped steering response anchor {target}"),
            None => anyhow!(
                "steering message {} was delivered without a terminal model response",
                delivery.message.id
            ),
        });
    }
    Ok(allowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::AgentOutput, model_standard::MessageRole};

    #[test]
    fn request_delivery_candidates_preserve_exact_ids_and_first_anchor() {
        for concentrated in [false, true] {
            let mut fixture: Vec<_> = (0..4_096)
                .map(|index| {
                    let role = if index == 4_079 {
                        MessageRole::User
                    } else {
                        MessageRole::Assistant
                    };
                    let mut row = CanonicalMessage::text(role, index.to_string());
                    let byte = if concentrated || index % 11 == 0 || index == 4_079 {
                        7
                    } else {
                        index % 251
                    };
                    row.id = MessageId::from_u128(((index as u128 + 1) << 8) | byte as u128);
                    row
                })
                .collect();
            let anchor = fixture[119].id;
            fixture[4_084] = fixture[119].clone();

            for count in [6, 24] {
                let mut rows = fixture.clone();
                let mut records = SteeringDeliveries::default();
                for index in 0..count {
                    let mut message = if index == 0 {
                        fixture[4_079].clone()
                    } else {
                        CanonicalMessage::text(MessageRole::User, index.to_string())
                    };
                    if index != 0 {
                        message.id = MessageId::from_u128(((8_000 + index as u128) << 8) | 7);
                    }
                    records.make_mut().push(SteeringDeliveryRecord {
                        message,
                        before_message_id: Some(anchor),
                        awaiting_anchor: false,
                    });
                }
                let mut expected = fixture.clone();
                for record in records.iter().skip(1) {
                    let first = expected.iter().position(|row| row.id == anchor).unwrap();
                    expected.insert(first, record.message.clone());
                }
                weave_deliveries_into_request(&mut rows, &mut records);
                assert_eq!(rows, expected);
                assert!(records.iter().all(|row| !row.awaiting_anchor));
                weave_deliveries_into_request(&mut rows, &mut records);
                assert_eq!(rows, expected);
            }
        }
    }

    #[test]
    fn common_anchor_batch_preserves_order_and_only_marks_appended_missing_deliveries() {
        let prefix: Vec<_> = (0..4_096)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "earlier"))
            .collect();
        let anchor = CanonicalMessage::text(MessageRole::Assistant, "response");
        let present = CanonicalMessage::text(MessageRole::User, "already present");
        let first = CanonicalMessage::text(MessageRole::User, "first");
        let second = CanonicalMessage::text(MessageRole::User, "second");
        let order = [&first, &present, &first, &second];
        for anchor_present in [false, true] {
            let mut messages = prefix.clone();
            messages.push(present.clone());
            if anchor_present {
                messages.push(anchor.clone());
            }
            let mut deliveries = SteeringDeliveries::default();
            deliveries
                .make_mut()
                .extend(order.into_iter().cycle().take(16).cloned().map(|message| {
                    SteeringDeliveryRecord {
                        message,
                        before_message_id: Some(anchor.id),
                        awaiting_anchor: false,
                    }
                }));

            weave_deliveries_into_request(&mut messages, &mut deliveries);
            assert_eq!(&messages[..prefix.len()], &prefix);
            let mut expected = vec![present.clone(), first.clone(), second.clone()];
            if anchor_present {
                expected.push(anchor.clone());
            }
            assert_eq!(&messages[prefix.len()..], &expected);
            let pending = deliveries
                .iter()
                .map(|row| row.awaiting_anchor)
                .collect::<Vec<_>>();
            assert_eq!(
                &pending[..4],
                &[!anchor_present, false, false, !anchor_present]
            );
            assert!(pending[4..].iter().all(|item| !item));
            weave_deliveries_into_request(&mut messages, &mut deliveries);
            assert_eq!(&messages[prefix.len()..], &expected);
        }
    }

    #[test]
    fn wide_request_anchors_follow_inserts_and_keep_first_occurrence() {
        let mut rows: Vec<_> = (0..8_192)
            .map(|n| CanonicalMessage::text(MessageRole::Assistant, n.to_string()))
            .collect();
        let anchor = rows[7_900].id;
        rows[8_000] = rows[7_900].clone();
        let mut records = SteeringDeliveries::default();
        for n in 0..128 {
            let target = match n {
                0 => Some(anchor),
                1 | 3 => Some(records[n - 1].message.id),
                2 => Some(crate::domain::new_message_id()),
                _ => Some(rows[7_900 + n].id),
            };
            records.make_mut().push(SteeringDeliveryRecord {
                message: CanonicalMessage::text(MessageRole::User, n.to_string()),
                before_message_id: target,
                awaiting_anchor: false,
            });
        }
        // Retrying an already visible delivery leaves its first insertion alone.
        let duplicate = records[0].clone();
        records.make_mut().push(duplicate);

        let mut expected = rows.clone();
        let mut pending = Vec::new();
        for delivery in records.iter() {
            let found = expected
                .iter()
                .any(|message| message.id == delivery.message.id);
            let anchor = delivery
                .before_message_id
                .and_then(|target| expected.iter().position(|message| message.id == target));
            pending.push(!found && anchor.is_none());
            if !found {
                expected.insert(anchor.unwrap_or(expected.len()), delivery.message.clone());
            }
        }
        weave_deliveries_into_request(&mut rows, &mut records);
        assert_eq!(rows, expected);
        assert_eq!(
            records
                .iter()
                .map(|record| record.awaiting_anchor)
                .collect::<Vec<_>>(),
            pending
        );
    }

    #[test]
    fn indexed_membership_keeps_duplicates_anchor_order_and_missing_anchor_errors() {
        let mut rows: Vec<_> = (0..128)
            .map(|n| CanonicalMessage::text(MessageRole::Assistant, n.to_string()))
            .collect();
        let anchor = rows[50].id;
        let duplicate = CanonicalMessage::text(MessageRole::User, "insert once");
        let existing = rows[80].clone();
        let missing_anchor = CanonicalMessage::text(MessageRole::User, "needs an anchor");
        let deliveries = [
            SteeringDeliveryRecord {
                message: existing,
                before_message_id: None,
                awaiting_anchor: false,
            },
            SteeringDeliveryRecord {
                message: duplicate.clone(),
                before_message_id: Some(anchor),
                awaiting_anchor: false,
            },
            SteeringDeliveryRecord {
                message: duplicate.clone(),
                before_message_id: Some(anchor),
                awaiting_anchor: false,
            },
            SteeringDeliveryRecord {
                message: missing_anchor.clone(),
                before_message_id: Some(crate::domain::new_message_id()),
                awaiting_anchor: false,
            },
        ];
        let mut records = SteeringDeliveries::default();
        records.make_mut().extend(deliveries.clone());
        let mut output = WorkflowOutput::new(AgentOutput::text("done"), rows.clone());
        assert!(
            weave_deliveries_into_output(&mut output, &deliveries)
                .unwrap_err()
                .to_string()
                .contains("dropped steering response anchor")
        );
        weave_deliveries_into_request(&mut rows, &mut records);
        assert_eq!(rows[50].id, duplicate.id);
        assert_eq!(rows[51].id, anchor);
        assert_eq!(rows.iter().filter(|row| row.id == duplicate.id).count(), 1);
        assert_eq!(rows.last().unwrap().id, missing_anchor.id);
        assert!(records[3].awaiting_anchor);
    }

    #[test]
    fn failure_keeps_pending_delivery_after_completed_work_without_inventing_a_response() {
        let completed = CanonicalMessage::text(MessageRole::Assistant, "completed work");
        let instruction = CanonicalMessage::text(MessageRole::User, "additional instruction");
        let delivery = SteeringDeliveryRecord {
            message: instruction.clone(),
            before_message_id: None,
            awaiting_anchor: true,
        };
        let mut progress = WorkflowHistoryUpdate::new(vec![completed.clone()]);
        let allowed =
            weave_deliveries_into_failed_history(&mut progress, std::slice::from_ref(&delivery))
                .unwrap();
        assert_eq!(
            progress.new_messages,
            vec![completed.clone(), instruction.clone()]
        );
        assert_eq!(allowed, HashSet::from([instruction.id]));
        weave_deliveries_into_failed_history(&mut progress, std::slice::from_ref(&delivery))
            .unwrap();
        assert_eq!(progress.new_messages.len(), 2);

        let mut success = WorkflowOutput::new(AgentOutput::text("done"), vec![completed]);
        assert!(weave_deliveries_into_output(&mut success, &[delivery]).is_err());
    }
}
