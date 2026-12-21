//! Module-owned presentation of opaque configuration. This metadata never
//! grants authority or replaces the implementation's configuration validation.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(test)]
mod object_default_tests;

#[cfg(test)]
mod enum_default_array_tests;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModuleConfigSchema {
    pub fields: Vec<ConfigField>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigField {
    pub key: String,
    pub title: String,
    pub description: String,
    pub value: ConfigValueSchema,
    pub default: Option<Value>,
    pub required: bool,
    pub advanced: bool,
    pub unit: Option<String>,
    /// Presentation grouping among sibling fields; never a configuration path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<ConfigSection>,
    /// Optional discovery hints for an editable string list. Never an allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestions: Option<ConfigSuggestions>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigSuggestions {
    Tools {},
    Exports { slot: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigSection {
    pub id: String,
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigValueSchema {
    Boolean {},
    Integer {
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    Number {},
    String {
        multiline: bool,
        secret: bool,
    },
    Enum {
        options: Vec<ConfigChoice>,
    },
    Array {
        items: Box<ConfigValueSchema>,
    },
    Object {
        fields: Vec<ConfigField>,
    },
    Json {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigChoice {
    pub value: Value,
    pub title: String,
}

impl ConfigField {
    pub fn new(key: &str, title: &str, description: &str, value: ConfigValueSchema) -> Self {
        Self {
            key: key.into(),
            title: title.into(),
            description: description.into(),
            value,
            default: None,
            required: false,
            advanced: false,
            unit: None,
            section: None,
            suggestions: None,
        }
    }
    pub fn with_default(mut self, value: impl Into<Value>) -> Self {
        self.default = Some(value.into());
        self
    }
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    pub fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
    pub fn unit(mut self, unit: &str) -> Self {
        self.unit = Some(unit.into());
        self
    }
    pub fn suggest_tools(mut self) -> Self {
        self.suggestions = Some(ConfigSuggestions::Tools {});
        self
    }
    pub fn suggest_exports(mut self, slot: &str) -> Self {
        self.suggestions = Some(ConfigSuggestions::Exports { slot: slot.into() });
        self
    }
    pub fn section(mut self, id: &str, title: &str, description: &str) -> Self {
        self.section = Some(ConfigSection {
            id: id.into(),
            title: title.into(),
            description: description.into(),
        });
        self
    }
}

impl ConfigValueSchema {
    pub fn text() -> Self {
        Self::String {
            multiline: false,
            secret: false,
        }
    }
    pub fn integer(minimum: i64) -> Self {
        Self::Integer {
            minimum: Some(minimum),
            maximum: None,
        }
    }
    pub fn strings() -> Self {
        Self::Array {
            items: Box::new(Self::text()),
        }
    }
    pub fn choices(options: &[(&str, &str)]) -> Self {
        Self::Enum {
            options: options
                .iter()
                .map(|(value, title)| ConfigChoice {
                    value: Value::String((*value).into()),
                    title: (*title).into(),
                })
                .collect(),
        }
    }
}

impl ModuleConfigSchema {
    /// Reject malformed presentation metadata at the process boundary.
    pub fn validate(&self) -> Result<(), String> {
        validate_fields(&self.fields, 0)
    }
}

fn validate_fields(fields: &[ConfigField], depth: usize) -> Result<(), String> {
    let mut keys = std::collections::BTreeSet::new();
    let mut sections = std::collections::BTreeMap::new();
    for field in fields {
        if field.key.trim().is_empty() || field.title.trim().is_empty() || !keys.insert(&field.key)
        {
            return Err(format!(
                "config schema has an empty or duplicate field {:?}",
                field.key
            ));
        }
        if let Some(section) = &field.section {
            if section.id.trim().is_empty() || section.title.trim().is_empty() {
                return Err(format!(
                    "config schema has an empty section id or title for {:?}",
                    field.key
                ));
            }
            if let Some(previous) = sections.insert(&section.id, section) {
                if previous != section {
                    return Err(format!(
                        "config schema has conflicting metadata for section {:?}",
                        section.id
                    ));
                }
            }
        }
        if let Some(suggestions) = &field.suggestions {
            let string_list = match &field.value {
                ConfigValueSchema::Array { items } => match items.as_ref() {
                    ConfigValueSchema::String { secret: false, .. } => true,
                    ConfigValueSchema::Enum { options } => {
                        options.iter().all(|option| option.value.is_string())
                    }
                    _ => false,
                },
                _ => false,
            };
            if !string_list {
                return Err(format!(
                    "config schema suggestions require a string list: {}",
                    field.key
                ));
            }
            if let ConfigSuggestions::Exports { slot } = suggestions {
                if slot.trim().is_empty() {
                    return Err("config schema suggestions need a nonempty export slot".into());
                }
            }
        }
        validate_type(&field.value, depth)?;
        if let Some(value) = &field.default {
            validate_value(&field.value, value)
                .map_err(|error| format!("config schema default for {}: {error}", field.key))?;
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq, Hash)]
enum EnumChoiceKey<'a> {
    String(&'a str),
    Bool(bool),
    Number(&'a serde_json::Number),
}

impl<'a> EnumChoiceKey<'a> {
    fn from_value(value: &'a Value) -> Option<Self> {
        match value {
            Value::String(value) => Some(Self::String(value)),
            Value::Bool(value) => Some(Self::Bool(*value)),
            Value::Number(value) => Some(Self::Number(value)),
            _ => None,
        }
    }
}

fn validate_type(schema: &ConfigValueSchema, depth: usize) -> Result<(), String> {
    if depth > 16 {
        return Err("config schema nesting exceeds 16".into());
    }
    match schema {
        ConfigValueSchema::Integer {
            minimum: Some(min),
            maximum: Some(max),
        } if min > max => return Err("config schema has an inverted integer range".into()),
        ConfigValueSchema::Enum { options } => {
            if options.is_empty() {
                return Err("config schema enum is empty".into());
            }
            const INVALID_CHOICE: &str = "config schema enum has an invalid or duplicate option";
            // A normal handful of choices already fits a cheap direct scan.
            // Large catalogs index borrowed primitives, including Number's
            // own equality (not numeric conversion or JSON text rendering).
            let mut seen = (options.len() >= 32).then(std::collections::HashSet::new);
            for (index, option) in options.iter().enumerate() {
                let Some(key) = EnumChoiceKey::from_value(&option.value) else {
                    return Err(INVALID_CHOICE.into());
                };
                if option.title.trim().is_empty()
                    || match &mut seen {
                        Some(seen) => {
                            #[cfg(test)]
                            tests::enum_probe();
                            !seen.insert(key)
                        }
                        None => options[..index].iter().any(|other| {
                            #[cfg(test)]
                            tests::enum_probe();
                            other.value == option.value
                        }),
                    }
                {
                    return Err(INVALID_CHOICE.into());
                }
            }
        }
        ConfigValueSchema::Object { fields } => validate_fields(fields, depth + 1)?,
        ConfigValueSchema::Array { items } => validate_type(items, depth + 1)?,
        _ => {}
    }
    Ok(())
}

fn validate_array_items(items: &ConfigValueSchema, array: &[Value]) -> bool {
    if let ConfigValueSchema::Enum { options } = items
        && options.len() >= 32
        && array.len() >= 32
        && let Some(allowed) = options
            .iter()
            .map(|option| {
                #[cfg(test)]
                enum_default_array_tests::visit_option();
                EnumChoiceKey::from_value(&option.value)
            })
            .collect::<Option<std::collections::HashSet<_>>>()
    {
        return array
            .iter()
            .all(|item| EnumChoiceKey::from_value(item).is_some_and(|key| allowed.contains(&key)));
    }
    array.iter().all(|item| validate_value(items, item).is_ok())
}

fn validate_value(schema: &ConfigValueSchema, value: &Value) -> Result<(), String> {
    let valid = match schema {
        ConfigValueSchema::Boolean {} => value.is_boolean(),
        ConfigValueSchema::Integer { minimum, maximum } => value.as_i64().is_some_and(|n| {
            minimum.is_none_or(|min| n >= min) && maximum.is_none_or(|max| n <= max)
        }),
        ConfigValueSchema::Number {} => value.is_number(),
        ConfigValueSchema::String { .. } => value.is_string(),
        ConfigValueSchema::Enum { options } => options.iter().any(|option| {
            #[cfg(test)]
            enum_default_array_tests::visit_option();
            option.value == *value
        }),
        ConfigValueSchema::Array { items } => value
            .as_array()
            .is_some_and(|array| validate_array_items(items, array)),
        ConfigValueSchema::Object { fields } => value.as_object().is_some_and(|object| {
            if fields.len() >= 32 && object.len() >= 32 {
                let mut declared = std::collections::HashMap::with_capacity(fields.len());
                for field in fields {
                    #[cfg(test)]
                    object_default_tests::visit_field();
                    // Preserve the direct lookup's first matching declaration.
                    declared.entry(field.key.as_str()).or_insert(&field.value);
                }
                return object.iter().all(|(key, item)| {
                    declared
                        .get(key.as_str())
                        .is_some_and(|schema| validate_value(schema, item).is_ok())
                });
            }
            object.iter().all(|(key, item)| {
                fields
                    .iter()
                    .find(|field| {
                        #[cfg(test)]
                        object_default_tests::visit_field();
                        field.key == *key
                    })
                    .is_some_and(|field| validate_value(&field.value, item).is_ok())
            })
        }),
        ConfigValueSchema::Json {} => true,
    };
    if valid {
        Ok(())
    } else {
        Err("value does not match its declared type or range".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static ENUM_PROBES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn enum_probe() {
        ENUM_PROBES.with(|count| count.set(count.get() + 1));
    }

    fn choice(value: impl Into<Value>) -> ConfigChoice {
        ConfigChoice {
            value: value.into(),
            title: "Profile".into(),
        }
    }

    fn validate_choices(options: Vec<ConfigChoice>) -> Result<(), String> {
        ModuleConfigSchema {
            fields: vec![ConfigField::new(
                "profile",
                "Profile",
                "",
                ConfigValueSchema::Enum { options },
            )],
        }
        .validate()
    }

    #[test]
    fn large_presentation_catalog_avoids_pairwise_uniqueness_scan() {
        let choices = (0..1024)
            .map(|index| choice(format!("profile_{index:04}")))
            .collect();
        ENUM_PROBES.set(0);
        validate_choices(choices).unwrap();
        let probes = ENUM_PROBES.get();
        eprintln!("uniqueness inputs examined for 1024 choices: {probes}");
        assert_eq!(probes, 1024, "catalog still scans earlier choices");
    }

    #[test]
    fn indexed_and_small_catalogs_use_the_same_primitive_equality() {
        use serde_json::json;
        for (first, second) in [
            (json!(-0.0), json!(0.0)),
            (json!(1), json!(1.0)),
            (json!(true), json!("true")),
            (json!("model"), json!("MODEL")),
            (json!("model"), json!("model")),
            (json!(u64::MAX), json!(u64::MAX)),
        ] {
            let expected = if first == second {
                Err("config schema enum has an invalid or duplicate option".to_owned())
            } else {
                Ok(())
            };
            let mut large: Vec<_> = (0..64)
                .map(|index| choice(format!("prefix_{index:02}")))
                .collect();
            large.extend([choice(first.clone()), choice(second.clone())]);
            assert_eq!(
                validate_choices(vec![choice(first), choice(second)]),
                expected
            );
            assert_eq!(validate_choices(large), expected);
        }
    }

    fn boolean(key: &str) -> ConfigField {
        ConfigField::new(key, key, "", ConfigValueSchema::Boolean {})
    }

    #[test]
    fn optional_sections_round_trip_without_changing_field_paths() {
        let plain = boolean("enabled").with_default(true);
        let encoded = serde_json::to_value(&plain).unwrap();
        assert!(encoded.get("section").is_none());
        assert_eq!(
            serde_json::from_value::<ConfigField>(encoded).unwrap(),
            plain
        );

        let grouped = ModuleConfigSchema {
            fields: vec![
                boolean("enabled").section("network", "Сеть", "Параметры транспорта"),
                boolean("retry")
                    .advanced()
                    .section("network", "Сеть", "Параметры транспорта"),
            ],
        };
        grouped.validate().unwrap();
        let encoded = serde_json::to_value(&grouped).unwrap();
        assert_eq!(encoded["fields"][0]["key"], "enabled");
        assert_eq!(encoded["fields"][1]["key"], "retry");
        assert_eq!(encoded["fields"][0]["section"]["id"], "network");
        assert_eq!(
            serde_json::from_value::<ModuleConfigSchema>(encoded).unwrap(),
            grouped
        );
    }

    #[test]
    fn list_suggestions_round_trip_without_restricting_values() {
        let schema = ModuleConfigSchema {
            fields: vec![
                ConfigField::new("sources", "Источники", "", ConfigValueSchema::strings())
                    .suggest_exports("context_provider")
                    .with_default(serde_json::json!(["custom-source"])),
                ConfigField::new("tools", "Инструменты", "", ConfigValueSchema::strings())
                    .suggest_tools(),
            ],
        };
        schema.validate().unwrap();
        let wire = serde_json::to_value(&schema).unwrap();
        assert_eq!(
            wire["fields"][0]["suggestions"],
            serde_json::json!({"type":"exports","slot":"context_provider"})
        );
        assert_eq!(
            serde_json::from_value::<ModuleConfigSchema>(wire).unwrap(),
            schema
        );
        for field in [
            boolean("bad").suggest_tools(),
            ConfigField::new("bad", "Bad", "", ConfigValueSchema::strings()).suggest_exports(" "),
        ] {
            assert!(
                ModuleConfigSchema {
                    fields: vec![field]
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn section_metadata_is_consistent_within_each_sibling_scope() {
        for (id, title) in [(" ", "Сеть"), ("network", " ")] {
            assert!(
                ModuleConfigSchema {
                    fields: vec![boolean("enabled").section(id, title, "")]
                }
                .validate()
                .is_err()
            );
        }
        for (title, description) in [("Другая группа", ""), ("Сеть", "Другое описание")]
        {
            assert!(
                ModuleConfigSchema {
                    fields: vec![
                        boolean("a").section("network", "Сеть", ""),
                        boolean("b").section("network", title, description),
                    ]
                }
                .validate()
                .unwrap_err()
                .contains("conflicting metadata")
            );
        }
        // Sections group siblings, so a nested object may reuse an id independently.
        ModuleConfigSchema {
            fields: vec![
                boolean("enabled").section("network", "Сеть", ""),
                ConfigField::new(
                    "nested",
                    "Вложенное",
                    "",
                    ConfigValueSchema::Object {
                        fields: vec![boolean("enabled").section("network", "Другая группа", "")],
                    },
                ),
            ],
        }
        .validate()
        .unwrap();
    }

    #[test]
    fn schema_rejects_bad_defaults_duplicates_and_unknown_shapes() {
        let field = ConfigField::new("enabled", "Включено", "", ConfigValueSchema::Boolean {})
            .with_default(true);
        ModuleConfigSchema {
            fields: vec![field.clone()],
        }
        .validate()
        .unwrap();
        assert!(
            ModuleConfigSchema {
                fields: vec![field.clone(), field]
            }
            .validate()
            .is_err()
        );
        let field = ConfigField::new("count", "Количество", "", ConfigValueSchema::integer(1))
            .with_default(0);
        assert!(
            ModuleConfigSchema {
                fields: vec![field]
            }
            .validate()
            .is_err()
        );
        assert!(
            serde_json::from_value::<ConfigValueSchema>(
                serde_json::json!({"type":"boolean","legacy":true})
            )
            .is_err()
        );
    }
}
