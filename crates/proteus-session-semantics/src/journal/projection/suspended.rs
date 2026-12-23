//! The storage worker may suspend a verified fold for its own process lifetime.
//! Composite execution owners are values in JSON, so encode this map as pairs.
use super::{CallId, ExecutionFactOwner, SharedMap, ToolResult};
use serde::{
    Deserializer, Serializer,
    de::{SeqAccess, Visitor},
};
use std::fmt;
use std::sync::Arc;

type Pending = SharedMap<ExecutionFactOwner, SharedMap<CallId, Arc<ToolResult>>>;

pub(super) fn serialize<S: Serializer>(pending: &Pending, out: S) -> Result<S::Ok, S::Error> {
    out.collect_seq(pending.iter())
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Pending, D::Error> {
    struct Pairs;

    impl<'de> Visitor<'de> for Pairs {
        type Value = Pending;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut pairs: A) -> Result<Pending, A::Error> {
            let mut pending = Pending::default();
            while let Some((owner, results)) = pairs.next_element()? {
                pending.insert(owner, results);
            }
            Ok(pending)
        }
    }

    input.deserialize_seq(Pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_stream_matches_old_pair_collection() {
        let owner = ExecutionFactOwner {
            execution_id: super::super::ExecutionId::from_uuid(uuid::Uuid::from_u128(1)),
            thread_id: None,
            turn_id: None,
        };
        let result = ToolResult::ok("call".into(), "ready");
        let populated: SharedMap<CallId, Arc<ToolResult>> =
            [(result.call_id.clone(), Arc::new(result))]
                .into_iter()
                .collect();
        for wire in [
            serde_json::to_string(&[
                (owner.clone(), SharedMap::new()),
                (owner.clone(), populated.clone()),
            ])
            .unwrap(),
            serde_json::to_string(&[(owner.clone(), populated), (owner, SharedMap::new())])
                .unwrap(),
            "[]".to_owned(),
            "[null]".to_owned(),
            "{}".to_owned(),
        ] {
            let expected = serde_json::from_str::<
                Vec<(ExecutionFactOwner, SharedMap<CallId, Arc<ToolResult>>)>,
            >(&wire)
            .map(|pairs| pairs.into_iter().collect::<Pending>());
            let actual = deserialize(&mut serde_json::Deserializer::from_str(&wire));
            match (expected, actual) {
                (Ok(old), Ok(new)) => {
                    assert_eq!(old.len(), new.len());
                    for (owner, results) in old.iter() {
                        assert_eq!(
                            serde_json::to_value(results).unwrap(),
                            serde_json::to_value(&new[owner]).unwrap()
                        );
                    }
                }
                (Err(old), Err(new)) => assert_eq!(old.to_string(), new.to_string()),
                _ => panic!("old and new diverged for {wire}"),
            }
        }
    }
}
