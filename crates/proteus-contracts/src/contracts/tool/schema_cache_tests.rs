use std::sync::Mutex;

use super::*;
use crate::domain::ToolSafety;
use serde_json::{Value, json};

struct ChangingTool(Arc<Mutex<ToolSpec>>);

#[async_trait]
impl Tool for ChangingTool {
    fn spec(&self) -> ToolSpec {
        self.0.lock().unwrap().clone()
    }

    async fn invoke(&self, call: &ToolCall, _ctx: ToolContext) -> Result<ToolResult> {
        Ok(ToolResult::ok(
            call.id.clone(),
            "not invoked by these tests",
        ))
    }
}

fn registry(schema: Value) -> (ToolRegistry, Arc<Mutex<ToolSpec>>) {
    let state = Arc::new(Mutex::new(ToolSpec::new(
        "probe",
        "original",
        schema,
        ToolSafety::ReadOnly,
    )));
    let mut registry = ToolRegistry::new();
    registry.register(ChangingTool(Arc::clone(&state))).unwrap();
    (registry, state)
}

#[test]
fn idle_retirement_skips_shared_and_in_use_validators_then_rechecks_the_schema() {
    let (source, state) = registry(json!({"type": "integer"}));
    let clone = source.clone();
    assert_eq!(source.release_idle_validators(), 0);
    drop(clone);
    let mut selected = ToolRegistry::new();
    selected.register_from(&source, "probe").unwrap();
    assert_eq!(source.release_idle_validators(), 0);
    drop(selected);

    let spec = source.spec("probe").unwrap();
    let live = source.tools["probe"].schema_cache.validator(&spec).unwrap();
    let weak = Arc::downgrade(&live);
    assert_eq!(source.release_idle_validators(), 0);
    drop(live);
    assert_eq!(source.release_idle_validators(), 1);
    assert!(weak.upgrade().is_none());
    assert_eq!(source.release_idle_validators(), 0);

    state.lock().unwrap().input_schema = json!({"type": "string"});
    let mut next = ToolRegistry::new();
    next.register_from(&source, "probe").unwrap();
    let spec = next.spec("probe").unwrap();
    for raw in ["123", r#""abc""#, "{"] {
        let call = ToolCall::new("call", "probe", json!(1)).with_raw_arguments(raw);
        assert_eq!(
            next.validate_call_args(&call, &spec),
            crate::domain::validate_tool_call_args(&call, &spec)
        );
    }
}

#[test]
fn reselection_shares_compilation_but_does_not_freeze_dynamic_specs() {
    let (source, state) = registry(json!({"type": "integer", "minimum": 1}));
    let original = source.spec("probe").unwrap();
    let cache = &source.tools["probe"].schema_cache;
    let compiled = cache.validator(&original).unwrap();
    let cloned = source.clone();
    assert!(Arc::ptr_eq(cache, &cloned.tools["probe"].schema_cache));

    let mut selected = ToolRegistry::new();
    selected.register_from(&source, "probe").unwrap();
    assert!(Arc::ptr_eq(cache, &selected.tools["probe"].schema_cache));
    assert!(Arc::ptr_eq(&compiled, &cache.validator(&original).unwrap()));

    {
        let mut current = state.lock().unwrap();
        current.input_schema = json!({"type": "integer", "minimum": 5});
        current.description = "current".into();
        current.safety = ToolSafety::Dangerous;
    }
    let current = selected.spec("probe").unwrap();
    assert_eq!(current.description, "current");
    assert_eq!(current.safety, ToolSafety::Dangerous);
    let call = ToolCall::new("call", "probe", json!(2));
    assert!(selected.validate_call_args(&call, &current).is_some());
    assert!(selected.validate_call_args(&call, &original).is_none());

    state.lock().unwrap().input_schema = json!({"type": "invalid-type"});
    let mut invalid_selection = ToolRegistry::new();
    assert!(invalid_selection.register_from(&source, "probe").is_err());
    assert!(invalid_selection.get("probe").is_none());
    assert!(
        selected
            .validate_call_args(&call, &selected.spec("probe").unwrap())
            .is_some()
    );
}

#[test]
fn independent_registrations_do_not_share_by_name_and_duplicates_still_fail() {
    let (source, _) = registry(json!({"type": "integer"}));
    let (other, _) = registry(json!({"type": "string"}));
    assert!(!Arc::ptr_eq(
        &source.tools["probe"].schema_cache,
        &other.tools["probe"].schema_cache
    ));
    let call = ToolCall::new("call", "probe", json!(2));
    assert!(
        source
            .validate_call_args(&call, &source.spec("probe").unwrap())
            .is_none()
    );
    assert!(
        other
            .validate_call_args(&call, &other.spec("probe").unwrap())
            .is_some()
    );

    let mut selected = ToolRegistry::new();
    selected.register_from(&source, "probe").unwrap();
    assert!(selected.register_from(&other, "probe").is_err());
    assert!(
        selected
            .validate_call_args(&call, &selected.spec("probe").unwrap())
            .is_none()
    );
    assert!(selected.register_from(&source, "missing").is_err());
}

#[test]
fn unknown_name_keeps_standalone_validation_behavior() {
    let (registry, _) = registry(json!({"type": "integer"}));
    let spec = ToolSpec::new(
        "unregistered",
        "test",
        json!({"type": "string"}),
        ToolSafety::ReadOnly,
    );
    let call = ToolCall::new("call", "unregistered", json!(1));
    assert_eq!(
        registry.validate_call_args(&call, &spec),
        crate::domain::validate_tool_call_args(&call, &spec)
    );
}

#[test]
fn registration_after_clone_keeps_catalogs_independent_and_specs_live() {
    let (mut original, probe) = registry(json!({"type": "integer", "minimum": 1}));
    let mut selected = original.clone();
    let snapshot = selected.clone();
    assert!(Arc::ptr_eq(&snapshot.tools, &selected.tools));

    let new_tool = |name: &str, schema: Value| {
        ChangingTool(Arc::new(Mutex::new(ToolSpec::new(
            name,
            "added after the registry was cloned",
            schema,
            ToolSafety::ReadOnly,
        ))))
    };
    selected
        .register(new_tool("selected_only", json!({"type": "string"})))
        .unwrap();
    original
        .register(new_tool("original_only", json!({"type": "boolean"})))
        .unwrap();

    let names = |registry: &ToolRegistry| {
        registry
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&original), ["original_only", "probe"]);
    assert_eq!(names(&selected), ["probe", "selected_only"]);
    assert_eq!(names(&snapshot), ["probe"]);
    assert!(!Arc::ptr_eq(&snapshot.tools, &selected.tools));
    assert!(snapshot.get("selected_only").is_none());
    assert!(selected.get("original_only").is_none());

    // Catalog sharing must not freeze a tool's current authority or schema.
    {
        let mut current = probe.lock().unwrap();
        current.description = "changed after both registries were extended".into();
        current.safety = ToolSafety::Dangerous;
        current.input_schema = json!({"type": "integer", "minimum": 7});
    }
    for registry in [&original, &selected, &snapshot] {
        let spec = registry.spec("probe").unwrap();
        assert_eq!(spec.safety, ToolSafety::Dangerous);
        assert_eq!(
            spec.description,
            "changed after both registries were extended"
        );
        assert!(
            registry
                .validate_call_args(&ToolCall::new("c", "probe", json!(6)), &spec)
                .is_some()
        );
        assert!(
            registry
                .validate_call_args(&ToolCall::new("c", "probe", json!(7)), &spec)
                .is_none()
        );
    }

    // Selecting an entry still preserves its source and existing cache, and
    // adding it to one clone must not expose it to the other registries.
    selected.register_from(&original, "original_only").unwrap();
    assert_eq!(
        names(&selected),
        ["original_only", "probe", "selected_only"]
    );
    assert_eq!(names(&original), ["original_only", "probe"]);
    assert_eq!(names(&snapshot), ["probe"]);
    assert!(Arc::ptr_eq(
        &original.tools["original_only"].schema_cache,
        &selected.tools["original_only"].schema_cache
    ));

    // Failed registrations are still atomic with respect to every clone.
    assert!(selected.register_from(&snapshot, "probe").is_err());
    assert!(
        selected
            .register(new_tool(
                "invalid",
                json!({"type": "not-a-json-schema-type"})
            ))
            .is_err()
    );
    assert!(selected.get("invalid").is_none());
    assert_eq!(
        names(&selected),
        ["original_only", "probe", "selected_only"]
    );
}

#[test]
fn specs_keep_fresh_names_and_source_label_tie_order() {
    let sources = [
        ToolSource::builtin("zeta"),
        ToolSource::Dynamic {
            origin: "alpha".into(),
        },
        ToolSource::Mcp {
            server: "zeta".into(),
        },
        ToolSource::builtin("alpha"),
        ToolSource::builtin("alpha"),
        ToolSource::ProviderHosted {
            provider: "alpha".into(),
        },
        ToolSource::Process {
            owner: ProcessToolOwner {
                component_id: "a".into(),
                module_id: "z".into(),
            },
        },
        ToolSource::Process {
            owner: ProcessToolOwner {
                component_id: "a/z".into(),
                module_id: "a".into(),
            },
        },
    ];
    let mut registry = ToolRegistry::new();
    let mut states = Vec::new();
    for (index, source) in sources.into_iter().enumerate() {
        let state = Arc::new(Mutex::new(ToolSpec::new(
            format!("registered_{index}"),
            source.label(),
            json!({"type": "object"}),
            ToolSafety::ReadOnly,
        )));
        state.lock().unwrap().metadata = json!({"registration_order": index});
        registry
            .register_with_source(source, ChangingTool(Arc::clone(&state)))
            .unwrap();
        states.push(state);
    }

    // Current specs can have colliding names even though registration keys
    // were unique. Sorting must still use source.label(), not HashMap order.
    for state in &states {
        state.lock().unwrap().name = "shared".into();
    }
    let mut labels: Vec<_> = states
        .iter()
        .map(|state| state.lock().unwrap().description.clone())
        .collect();
    labels.sort();
    let specs = registry.specs();
    assert!(specs.iter().all(|spec| spec.name == "shared"));
    assert_eq!(
        specs
            .iter()
            .map(|spec| &spec.description)
            .collect::<Vec<_>>(),
        labels.iter().collect::<Vec<_>>()
    );

    states[0].lock().unwrap().name = "first".into();
    let specs = registry.specs();
    assert_eq!(specs[0].name, "first");
    assert_eq!(specs[0].description, "builtin:zeta");
    assert_eq!(
        specs,
        registry
            .entries()
            .into_iter()
            .map(|(_, spec)| spec)
            .collect::<Vec<_>>()
    );
}
