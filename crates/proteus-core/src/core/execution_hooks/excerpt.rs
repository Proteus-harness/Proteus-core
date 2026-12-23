//! Recording policy only. The normal immutable-part and hook response checks
//! run first. The model journal already records the request-scoped excerpt.
use crate::{
    contracts::HookEvent,
    model_standard::{CanonicalMessage, ContentPart, MessageRole, PartProvenance, PartScope},
};
use ring::digest::{Context, SHA256};
use std::fmt::Write;

pub(super) fn advertise(event: &mut HookEvent) {
    let request = match event {
        HookEvent::BeforeModel { request, .. } => request,
        HookEvent::BeforeContext { input, .. } => {
            let Some(request) = &mut input.request else {
                return;
            };
            request
        }
        _ => return,
    };
    if request.metadata.is_null() || request.metadata.is_object() {
        request.metadata["proteus/result_excerpt_v1"] = true.into();
    }
}

fn marker(output: &str) -> String {
    let mut digest = Context::new(&SHA256);
    digest.update(b"proteus/ocm/output-v1\0");
    digest.update(output.as_bytes());
    let mut marker =
        String::from("\n[OCM: middle omitted; original $PROTEUS_CONTEXT/archive/blocks/");
    for b in &digest.finish().as_ref()[..12] {
        write!(marker, "{b:02x}").unwrap();
    }
    marker.push_str(".txt]\n");
    marker
}

pub(super) fn matches(original: &CanonicalMessage, projected: &CanonicalMessage) -> bool {
    if original.id != projected.id
        || original.role != MessageRole::Tool
        || projected.role != original.role
        || original.phase != projected.phase
        || original.name != projected.name
        || original.tool_call_id != projected.tool_call_id
        || original.metadata != projected.metadata
    {
        return false;
    }
    let ([a], [b]) = (original.parts.as_slice(), projected.parts.as_slice()) else {
        return false;
    };
    let (ContentPart::ToolResult { result: old }, ContentPart::ToolResult { result: new }) =
        (&a.payload, &b.payload)
    else {
        return false;
    };
    if a.part_id == b.part_id
        || a.scope != PartScope::Conversation
        || a.provenance != PartProvenance::Tool
        || b.scope != PartScope::Request
        || b.provenance != PartProvenance::ContextBuilder
        || old.call_id != new.call_id
        || !old.ok
        || !new.ok
        || old.error.is_some()
        || new.error.is_some()
        || !old.content.is_empty()
        || !new.content.is_empty()
        || old.metadata != new.metadata
        || new.output.len() >= old.output.len()
    {
        return false;
    }
    let mark = marker(&old.output);
    new.output.split_once(&mark).is_some_and(|(head, tail)| {
        !head.is_empty()
            && !tail.is_empty()
            && old.output.starts_with(head)
            && old.output.ends_with(tail)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ToolResult;
    use crate::model_standard::CanonicalPart;

    #[test]
    fn only_exact_head_and_tail_of_the_same_tool_outcome_qualify() {
        let source = format!("start{}end", "x".repeat(4096));
        let old = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("a".into(), source.clone()),
            }],
        )
        .with_tool_call_id("a".into());
        let make = |text: String| {
            let mut row = old.clone();
            row.parts = vec![CanonicalPart::new(
                PartProvenance::ContextBuilder,
                PartScope::Request,
                ContentPart::ToolResult {
                    result: ToolResult::ok("a".into(), text),
                },
            )]
            .into();
            row
        };
        let mark = marker(&source);
        let ok = make(format!("start{mark}end"));
        assert!(matches(&old, &ok));
        for bad in [
            format!("stop{mark}end"),
            format!("start{mark}other"),
            format!("start{}end", marker("else")),
            "startend".into(),
        ] {
            assert!(!matches(&old, &make(bad)));
        }
        let mut bad = ok.clone();
        bad.parts[0].scope = PartScope::Conversation;
        assert!(!matches(&old, &bad));
        let mut bad = ok.clone();
        if let ContentPart::ToolResult { result } = &mut bad.parts[0].payload {
            result.metadata = serde_json::json!({"exit_code":0});
        }
        assert!(!matches(&old, &bad));
        let mut bad = ok;
        bad.tool_call_id = Some("other".into());
        assert!(!matches(&old, &bad));
    }
}
