use super::*;
use std::cell::Cell;

thread_local! {
    static LOOKUPS: Cell<usize> = const { Cell::new(0) };
}
pub(super) fn visit_field() {
    LOOKUPS.with(|n| n.set(n.get() + 1));
}
fn schema(count: usize, kind: ConfigValueSchema) -> ConfigValueSchema {
    ConfigValueSchema::Object {
        fields: (0..count)
            .map(|index| {
                ConfigField::new(&format!("column_{index:03}"), "Column", "", kind.clone())
            })
            .collect(),
    }
}
fn check(schema: ConfigValueSchema, value: Value) -> Result<(), String> {
    ModuleConfigSchema {
        fields: vec![ConfigField::new("columns", "Columns", "", schema).with_default(value)],
    }
    .validate()
}
fn defaults(count: usize) -> Value {
    Value::Object(
        (0..count)
            .map(|i| (format!("column_{i:03}"), Value::Bool(true)))
            .collect(),
    )
}
#[test]
fn large_object_default_does_not_rescan_fields_for_each_key() {
    LOOKUPS.set(0);
    check(schema(128, ConfigValueSchema::Boolean {}), defaults(128)).unwrap();
    let visits = LOOKUPS.get();
    eprintln!("field visits while validating 128 ordinary default values: {visits}");
    assert_eq!(visits, 128, "field lookup still rescans the schema");
}
#[test]
fn typed_defaults_keep_the_same_errors_and_exact_keys() {
    for count in [3, 64] {
        let shape = schema(count, ConfigValueSchema::Boolean {});
        let mut default = defaults(count);
        check(shape.clone(), default.clone()).unwrap();
        default["column_001"] = Value::String("true".into());
        assert!(
            check(shape.clone(), default)
                .unwrap_err()
                .starts_with("config schema default for columns:")
        );
        let mut default = defaults(count);
        let object = default.as_object_mut().unwrap();
        object.remove("column_001");
        object.insert("COLUMN_001".into(), Value::Bool(true));
        assert!(
            check(shape, default)
                .unwrap_err()
                .starts_with("config schema default for columns:")
        );
    }
}

#[test]
fn object_lookup_keeps_first_matching_field_in_existing_order() {
    for count in [3, 64] {
        let mut shape = schema(count, ConfigValueSchema::Boolean {});
        let ConfigValueSchema::Object { fields } = &mut shape else {
            unreachable!()
        };
        let duplicate = ConfigField::new("column_001", "Column", "", ConfigValueSchema::text());
        fields.push(duplicate);
        // Public validate() rejects duplicate declarations separately. This
        // probes the underlying lookup directly without losing first-match.
        assert!(validate_value(&shape, &defaults(count)).is_ok());
        let ConfigValueSchema::Object { fields } = &mut shape else {
            unreachable!()
        };
        let last = fields.len() - 1;
        fields.swap(1, last);
        assert!(validate_value(&shape, &defaults(count)).is_err());
    }
}
