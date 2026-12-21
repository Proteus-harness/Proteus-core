use super::*;
use serde_json::json;
use std::cell::Cell;
thread_local! {
    static OPTION_VISITS: Cell<usize> = const { Cell::new(0) };
}
pub(super) fn visit_option() {
    OPTION_VISITS.with(|n| n.set(n.get() + 1));
}
fn check(options: Vec<Value>, defaults: Vec<Value>) -> Result<(), String> {
    ModuleConfigSchema {
        fields: vec![
            ConfigField::new(
                "selected",
                "Selected",
                "",
                ConfigValueSchema::Array {
                    items: Box::new(ConfigValueSchema::Enum {
                        options: options
                            .into_iter()
                            .map(|value| ConfigChoice {
                                value,
                                title: "Choice".into(),
                            })
                            .collect(),
                    }),
                },
            )
            .with_default(Value::Array(defaults)),
        ],
    }
    .validate()
}
fn choices(count: usize) -> Vec<Value> {
    (0..count).map(|n| json!(format!("model_{n:03}"))).collect()
}
#[test]
fn validates_large_default_array_without_rescanning_allowed_options() {
    let options = choices(128);
    OPTION_VISITS.set(0);
    check(options.clone(), options).unwrap();
    let visits = OPTION_VISITS.get();
    eprintln!("allowed option visits for 128 defaults in a 128-choice catalog: {visits}");
    assert_eq!(
        visits, 128,
        "array defaults rescan the same enum for every member"
    );
}
#[test]
fn small_and_indexed_defaults_keep_case_numeric_type_and_repetition() {
    for count in [3, 64] {
        let mut options = choices(count);
        options.extend([json!(true), json!("true"), json!(-0.0), json!(3)]);
        let mut defaults = choices(count);
        defaults.extend([
            json!(true),
            json!("true"),
            json!(-0.0),
            json!(3),
            json!("model_001"),
        ]);
        check(options.clone(), defaults.clone()).unwrap();
        for value in [json!("MODEL_001"), json!(false), json!(null), json!(3.0)] {
            let mut changed = defaults.clone();
            changed[1] = value.clone();
            let want = options.contains(&value);
            assert_eq!(check(options.clone(), changed).is_ok(), want);
        }
        defaults[1] = json!(0.0);
        assert_eq!(
            check(options.clone(), defaults).is_ok(),
            options.contains(&json!(0.0))
        );
    }
}
