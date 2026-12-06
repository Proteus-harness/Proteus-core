//! The storage worker may suspend a verified fold for its own process lifetime.
//! Composite execution owners are values in JSON, so encode this map as pairs.
use super::{CallId, ExecutionFactOwner, SharedMap, ToolResult};
use serde::{Deserialize, Deserializer, Serializer};
use std::sync::Arc;

type Pending = SharedMap<ExecutionFactOwner, SharedMap<CallId, Arc<ToolResult>>>;

pub(super) fn serialize<S: Serializer>(pending: &Pending, out: S) -> Result<S::Ok, S::Error> {
    out.collect_seq(pending.iter())
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Pending, D::Error> {
    Vec::<(ExecutionFactOwner, SharedMap<CallId, Arc<ToolResult>>)>::deserialize(input)
        .map(|entries| entries.into_iter().collect())
}
