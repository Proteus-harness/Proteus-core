//! Wire-only references to runs of v1 stubs. The bound sequence contains no
//! bodies. The sender can split a run around an insertion but cannot choose
//! a source offset, skip an entry or expand the same entry twice.
use anyhow::{Result, ensure};
use proteus_contracts::{
    contracts::HISTORY_REF_KEY,
    model_standard::{CanonicalMessage as Row, MessageRole},
};

const MIN_REFS: usize = 32;
const MAX_REFS: usize = 32_768;

fn stub(row: &Row) -> bool {
    row.metadata.history_ref_digest().is_some()
        && row.parts.is_empty()
        && matches!(row.role, MessageRole::Assistant | MessageRole::Tool)
}

// One bounded slot per export. In addition to the row count, cap the
// variable-size names and call IDs retained by an idle hook process.
pub(super) fn eligible(rows: &[Row]) -> bool {
    if rows.len() < MIN_REFS {
        return false;
    }
    let mut count = 0;
    let mut remaining = 4 * 1024 * 1024usize;
    for row in rows.iter().filter(|r| r.metadata.is_history_ref()) {
        if !stub(row) {
            return false;
        }
        count += 1;
        let bytes = row.name.as_ref().map_or(0, |s| s.len())
            + row.tool_call_id.as_ref().map_or(0, |s| s.as_str().len());
        if count > MAX_REFS || bytes > remaining {
            return false;
        }
        remaining -= bytes;
    }
    count >= MIN_REFS
}

// Called only on an eligible opening. Avoid materializing two JSON maps
// (the envelope and digest metadata) per archived row in both processes.
pub(super) fn opening(rows: Vec<Row>) -> serde_json::Result<serde_json::Value> {
    let mut wire = Vec::with_capacity(rows.len());
    for row in rows {
        wire.push(if stub(&row) {
            let digest = row.metadata.history_ref_digest().expect("stub");
            serde_json::to_value((
                row.id,
                row.role,
                row.phase,
                row.name,
                row.tool_call_id,
                crate::digest_hex::encode(digest),
            ))?
        } else {
            serde_json::to_value(row)?
        });
    }
    Ok(serde_json::Value::Array(wire))
}

fn marker(first: &Row, count: usize) -> Row {
    let mut row = first.clone();
    // Serializing from the compact digest doesn't materialize a JSON object
    // in the immutable opening for every run anchor.
    let digest = crate::digest_hex::encode(
        first
            .metadata
            .history_ref_digest()
            .expect("run anchor is a stub"),
    );
    row.metadata = serde_json::json!({(HISTORY_REF_KEY): {
        "run_v1": count, "first": digest
    }})
    .into();
    row
}

pub(super) struct EligibleRows<'a>(&'a [Row]);

pub(super) fn admit(rows: &[Row]) -> Option<EligibleRows<'_>> {
    eligible(rows).then_some(EligibleRows(rows))
}

pub(super) fn packed(rows: &[Row]) -> Option<Vec<Row>> {
    pack_admitted(admit(rows)?)
}

pub(super) fn pack_admitted(EligibleRows(rows): EligibleRows<'_>) -> Option<Vec<Row>> {
    // Eligibility checked the complete immutable opening. Each adjacent
    // pair of admitted references collapses one row on the wire. A chat
    // with isolated references cannot repay the cost of cloning its rows.
    let mut previous_ref = false;
    let mut removed = 0;
    for row in rows {
        let current_ref = row.metadata.is_history_ref();
        removed += usize::from(previous_ref && current_ref);
        previous_ref = current_ref;
    }
    if removed < MIN_REFS / 2 {
        return None;
    }

    let mut result = Vec::with_capacity(rows.len() - removed);
    let mut rest = rows;
    while let Some(first) = rest.first() {
        if !stub(first) {
            result.push(first.clone());
            rest = &rest[1..];
            continue;
        }
        let count = rest.iter().take_while(|r| stub(r)).count();
        if count == 1 {
            result.push(first.clone());
        } else {
            result.push(marker(first, count));
        }
        rest = &rest[count..];
    }
    debug_assert_eq!(result.len(), rows.len() - removed);
    Some(result)
}

pub(super) fn has_runs(rows: &[Row]) -> bool {
    rows.iter().any(|r| {
        r.metadata.is_history_ref()
            && r.metadata.history_ref_digest().is_none()
            && r.metadata[HISTORY_REF_KEY].get("run_v1").is_some()
    })
}

pub(super) fn expanded(rows: &[Row], opening: &[Row]) -> Result<Vec<Row>> {
    let mut source = opening.iter().filter(|r| stub(r));
    let mut result = Vec::with_capacity(rows.len() + opening.len().min(MAX_REFS));
    let mut used = 0;
    for row in rows {
        if !row.metadata.is_history_ref() {
            result.push(row.clone());
            continue;
        }
        let first = source
            .next()
            .ok_or_else(|| anyhow::anyhow!("unknown history run"))?;
        let count = expansion_count(row, first, used)?;
        used += count;
        result.push(first.clone());
        for _ in 1..count {
            let next = source
                .next()
                .ok_or_else(|| anyhow::anyhow!("history run exceeds opening"))?;
            result.push(next.clone());
        }
    }
    ensure!(
        used <= MAX_REFS && source.next().is_none(),
        "incomplete history runs"
    );
    Ok(result)
}

fn expansion_count(row: &Row, first: &Row, used: usize) -> Result<usize> {
    if row.metadata.history_ref_digest().is_some() {
        ensure!(row == first, "invalid history run length");
        return Ok(1);
    }

    // The checked history key is present, but this is not compact metadata.
    // Inspect the received object directly: comparing to the stub's JSON
    // would pin it, and constructing an expected marker allocates two maps.
    let object = row
        .metadata
        .as_object()
        .expect("history reference is an object");
    let value = &object[HISTORY_REF_KEY];
    let digest = first
        .metadata
        .history_ref_digest()
        .expect("run anchor is a stub");
    let has_digest = |value: &serde_json::Value| {
        value
            .as_str()
            .is_some_and(|text| crate::digest_hex::matches(digest, text))
    };
    // Check the full non-metadata envelope against the opening. The exact
    // metadata shape and value are checked independently below.
    let envelope_matches = || first.matches_history_reference(row, &row.metadata);
    // A locally edited representation can spell a canonical singleton
    // without being in the compact variant; accept the same value.
    if object.len() == 1 && has_digest(value) && envelope_matches() {
        return Ok(1);
    }

    let count = value["run_v1"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (2..=MAX_REFS).contains(n))
        .ok_or_else(|| anyhow::anyhow!("invalid history run length"))?;
    ensure!(
        count <= MAX_REFS.saturating_sub(used)
            && object.len() == 1
            && value.as_object().is_some_and(|marker| marker.len() == 2)
            && has_digest(&value["first"])
            && envelope_matches(),
        "invalid history run anchor"
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn refs() -> Vec<Row> {
        (0..64)
            .map(|i| {
                let mut row = Row::new(
                    if i % 2 == 0 {
                        MessageRole::Assistant
                    } else {
                        MessageRole::Tool
                    },
                    vec![],
                );
                row.metadata = json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
                row
            })
            .collect()
    }

    #[test]
    fn history_runs_preserve_interleaved_steering_insertions_and_unpacked_singletons() {
        let opening = refs();
        let mut input = opening.clone();
        input.insert(1, Row::text(MessageRole::User, "steer"));
        input.insert(23, Row::text(MessageRole::Developer, "insert"));
        input.push(Row::text(MessageRole::Assistant, "unarchived"));
        let wire = packed(&input).unwrap();
        assert_eq!(wire.len(), 6);
        assert_eq!(wire[0], opening[0]);
        assert_eq!(wire[1], input[1]);
        let decoded: Vec<Row> =
            serde_json::from_value(serde_json::to_value(&wire).unwrap()).unwrap();
        assert!(has_runs(&decoded));
        assert_eq!(expanded(&decoded, &opening).unwrap(), input);
        assert!(expanded(&decoded, &refs()).is_err());
        assert!(packed(&opening[..31]).is_none());
        for role in [
            MessageRole::User,
            MessageRole::System,
            MessageRole::Developer,
        ] {
            let mut bad = opening.clone();
            bad[16].role = role;
            assert!(packed(&bad).is_none());
        }
    }

    #[test]
    fn history_runs_reject_partial_extra_edited_or_unbounded_sequences() {
        let opening = refs();
        let wire = packed(&opening).unwrap();
        assert_eq!(wire.len(), 1);
        assert!(expanded(&[wire[0].clone(), wire[0].clone()], &opening).is_err());
        for n in [
            json!(0),
            json!(1),
            json!(-3),
            json!(63),
            json!(65),
            json!(u64::MAX),
            json!("64"),
        ] {
            let mut bad = wire.clone();
            bad[0].metadata[HISTORY_REF_KEY]["run_v1"] = n;
            assert!(expanded(&bad, &opening).is_err());
        }
        let mut bad = wire.clone();
        bad[0].metadata[HISTORY_REF_KEY]["first"] = json!("wrong");
        assert!(expanded(&bad, &opening).is_err());
        let mut bad = wire.clone();
        bad[0].name = Some("changed".into());
        assert!(expanded(&bad, &opening).is_err());
        let mut bad = wire.clone();
        bad[0].parts = Row::text(MessageRole::Assistant, "body").parts;
        assert!(expanded(&bad, &opening).is_err());
        assert!(packed(&bad).is_none());
        let mut moved = vec![marker(&opening[32], 32), marker(&opening[0], 32)];
        assert!(expanded(&moved, &opening).is_err());
        moved.reverse();
        assert_eq!(expanded(&moved, &opening).unwrap(), opening);
    }
    #[test]
    fn run_anchor_retains_exact_envelope_and_noncompact_singleton_value() {
        let mut opening = refs();
        opening[1].phase = Some(proteus_contracts::model_standard::MessagePhase::Commentary);
        opening[1].name = Some("worker".into());
        opening[1].tool_call_id = Some("prior-call".into());

        let mut singleton = opening[0].clone();
        let original = singleton.metadata[HISTORY_REF_KEY].clone();
        singleton.metadata[HISTORY_REF_KEY] = original;
        assert!(singleton.metadata.history_ref_digest().is_none());
        let run = marker(&opening[1], opening.len() - 1);
        let wire = vec![singleton, run];
        assert_eq!(expanded(&wire, &opening).unwrap(), opening);

        for changed_field in 0..4 {
            let mut changed = wire.clone();
            match changed_field {
                0 => changed[1].phase = None,
                1 => changed[1].tool_call_id = Some("different-call".into()),
                2 => changed[1].metadata["extra"] = json!(true),
                _ => changed[1].metadata[HISTORY_REF_KEY]["extra"] = json!(true),
            }
            assert_eq!(
                expanded(&changed, &opening).unwrap_err().to_string(),
                "invalid history run anchor"
            );
            // A missing singleton now refers to the next source row.
            changed.remove(0);
            assert!(expanded(&changed, &opening).is_err());
        }
    }

    #[test]
    fn pack_requires_exactly_the_existing_net_savings() {
        let opening = refs();
        for joined in [1, MIN_REFS / 2, MIN_REFS / 2 + 1] {
            let mut input = opening[..joined].to_vec();
            for stub in &opening[joined..] {
                input.push(Row::text(MessageRole::User, "a normal interleaved turn"));
                input.push(stub.clone());
            }
            assert!(eligible(&input));
            if joined <= MIN_REFS / 2 {
                assert!(packed(&input).is_none());
            } else {
                let packed = packed(&input).expect("exact minimum rows saved");
                assert_eq!(packed.len(), input.len() - MIN_REFS / 2);
                assert_eq!(expanded(&packed, &opening).unwrap(), input);
            }

            // The front of the history may already contain an adequate run.
            // Continue checking every remaining reference before packing it.
            input.last_mut().unwrap().name = Some("x".repeat(4 * 1024 * 1024 + 1));
            assert!(!eligible(&input));
            assert!(packed(&input).is_none());
        }
    }
}
