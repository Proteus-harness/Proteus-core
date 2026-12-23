//! Completed calls retain their identity, not an inline JSON value or raw
//! argument buffer. Both representations use the existing ToolCall wire type.
use super::{CallId, IndexMap, ToolLifecycle};
use proteus_contracts::domain::{ToolCall, ToolCallSurface};
use serde::{Deserialize, Serialize, de::MapAccess};
use std::sync::Arc;

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "ToolCall")]
pub(super) enum RetainedCall {
    Pending(Box<ToolCall>),
    Completed {
        id: Box<str>,
        name: Box<str>,
        surface: ToolCallSurface,
    },
}

impl From<ToolCall> for RetainedCall {
    fn from(call: ToolCall) -> Self {
        Self::Pending(Box::new(call))
    }
}

impl Serialize for RetainedCall {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Pending(call) => call.serialize(serializer),
            Self::Completed { id, name, surface } => {
                ToolCall::new(id.as_ref(), name.as_ref(), serde_json::Value::Null)
                    .with_surface(*surface)
                    .serialize(serializer)
            }
        }
    }
}

impl ToolLifecycle {
    pub(super) fn requested(&self) -> Option<&ToolCall> {
        match &self.call {
            Some(RetainedCall::Pending(call)) => Some(call),
            _ => None,
        }
    }

    pub(super) fn complete(&mut self) {
        self.completed = true;
        // Keep Some for duplicate requests. Late subagent bindings still
        // validate the owner, admission and binding stored in the lifecycle.
        self.call = self.call.take().map(|call| match call {
            RetainedCall::Pending(call) => RetainedCall::Completed {
                id: call.id.into_boxed_str(),
                name: call.name.into_boxed_str(),
                surface: call.surface,
            },
            closed => closed,
        });
    }
}

// Legacy snapshots can contain full arguments even for completed calls.
// Compact each entry before decoding the next: do not hold an intermediate
// Vec and a second persistent map for the entire session.
pub(super) fn restore_tool_calls<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<IndexMap<CallId, Arc<ToolLifecycle>>, D::Error> {
    struct Calls;
    impl<'de> serde::de::Visitor<'de> for Calls {
        type Value = IndexMap<CallId, Arc<ToolLifecycle>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            // Match the legacy im::OrdMap diagnostic for non-map input.
            f.write_str("a sequence")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut calls = IndexMap::new();
            while let Some((id, mut lifecycle)) = map.next_entry::<CallId, ToolLifecycle>()? {
                if lifecycle.completed {
                    lifecycle.complete();
                }
                calls.insert(id, Arc::new(lifecycle));
            }
            Ok(calls)
        }
    }
    input.deserialize_map(Calls)
}
