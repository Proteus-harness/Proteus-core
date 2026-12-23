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

fn marker(first: &Row, count: usize) -> Row {
    let mut row = first.clone();
    row.metadata = serde_json::json!({(HISTORY_REF_KEY): {
        "run_v1": count, "first": first.metadata[HISTORY_REF_KEY]
    }})
    .into();
    row
}

pub(super) fn packed(rows: &[Row]) -> Option<Vec<Row>> {
    if !eligible(rows) {
        return None;
    }
    let refs = rows.iter().filter(|r| stub(r)).count();

    let mut result = Vec::with_capacity(rows.len() - refs + 1);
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
    (result.len() + MIN_REFS / 2 <= rows.len()).then_some(result)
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
        if row == first {
            used += 1;
            result.push(first.clone());
            continue;
        }
        let count = row.metadata[HISTORY_REF_KEY]["run_v1"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (2..=MAX_REFS).contains(n))
            .ok_or_else(|| anyhow::anyhow!("invalid history run length"))?;
        used += count;
        ensure!(
            used <= MAX_REFS && *row == marker(first, count),
            "invalid history run anchor"
        );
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
}
