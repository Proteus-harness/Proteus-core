use super::ToolSelectionOutput;
use crate::domain::{ToolSafety, ToolSpec};
use serde_json::json;

fn candidates(size: usize) -> Vec<ToolSpec> {
    (0..size)
        .map(|index| ToolSpec::new(
            format!("tool_{index:05}"), "Selection authority fixture",
            json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            ToolSafety::ReadOnly,
        ))
        .collect()
}

#[test]
fn large_selection_accepts_any_matching_definition_among_duplicate_candidate_names() {
    let original = candidates(256);
    let selected = ToolSelectionOutput::new(original.clone());
    let mut duplicated = original.clone();
    for tool in &original {
        let mut different = tool.clone();
        different.metadata = json!({"different_definition": true});
        duplicated.push(different);
    }
    // A first-wins or last-wins map incorrectly rejects one of these orders.
    selected.validate_against(&duplicated).unwrap();
    duplicated.reverse();
    selected.validate_against(&duplicated).unwrap();
    // Accepting a group member still requires full ToolSpec equality.
    let mut invented = original;
    invented[17].input_schema = json!({"type": "number"});
    assert_eq!(
        ToolSelectionOutput::new(invented)
            .validate_against(&duplicated)
            .unwrap_err()
            .to_string(),
        "tool selection changed or invented registered tool 'tool_00017'"
    );
}

#[test]
fn large_selection_reports_the_first_selected_error_before_later_duplicate_or_invalid_tools() {
    let candidates = candidates(256);
    let mut duplicate = candidates.clone();
    duplicate.push(candidates[0].clone());
    assert_eq!(
        ToolSelectionOutput::new(duplicate)
            .validate_against(&candidates)
            .unwrap_err()
            .to_string(),
        "duplicate selected tool: tool_00000"
    );
    let mut invalid_first = candidates.clone();
    invalid_first[0].description = "a different definition".into();
    invalid_first.push(candidates[0].clone());
    assert_eq!(
        ToolSelectionOutput::new(invalid_first)
            .validate_against(&candidates)
            .unwrap_err()
            .to_string(),
        "tool selection changed or invented registered tool 'tool_00000'"
    );
    let mut duplicate_first = candidates.clone();
    duplicate_first[1] = candidates[0].clone();
    duplicate_first[2].description = "a different definition".into();
    assert_eq!(
        ToolSelectionOutput::new(duplicate_first)
            .validate_against(&candidates)
            .unwrap_err()
            .to_string(),
        "duplicate selected tool: tool_00000"
    );
}

#[test]
fn small_and_subset_selections_keep_the_same_authority_rules() {
    ToolSelectionOutput::new(vec![])
        .validate_against(&[])
        .unwrap();
    for size in [1, 16, 64, 256, 1024] {
        let mut candidates = candidates(size);
        let mut first = candidates[0].clone();
        let last = candidates.last().unwrap().clone();
        candidates.reverse();
        let subset = if size == 1 {
            vec![last]
        } else {
            vec![first.clone(), last]
        };
        ToolSelectionOutput::new(subset)
            .validate_against(&candidates)
            .unwrap();
        first.metadata = json!({"changed": true});
        assert_eq!(
            ToolSelectionOutput::new(vec![first])
                .validate_against(&candidates)
                .unwrap_err()
                .to_string(),
            "tool selection changed or invented registered tool 'tool_00000'"
        );
    }
    assert_eq!(
        ToolSelectionOutput::new(candidates(1))
            .validate_against(&[])
            .unwrap_err()
            .to_string(),
        "tool selection changed or invented registered tool 'tool_00000'"
    );
}

#[test]
fn selected_name_is_consumed_even_if_the_catalog_contains_multiple_definitions() {
    for size in [63, 64] {
        let mut catalog = candidates(size);
        let mut alternative = catalog[0].clone();
        alternative.description.push('!');
        catalog.push(alternative.clone());
        let mut tools = catalog[..size].to_vec();
        tools[1] = alternative;
        let mut output = ToolSelectionOutput::new(tools);
        assert_eq!(
            output.validate_against(&catalog).unwrap_err().to_string(),
            "duplicate selected tool: tool_00000"
        );
        output.tools[1].name = "absent".into();
        assert_eq!(
            output.validate_against(&catalog).unwrap_err().to_string(),
            "tool selection changed or invented registered tool 'absent'"
        );
    }
}
