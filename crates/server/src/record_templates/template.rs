//! A record template as `schemas/record-template.schema.json` describes it (design 4.3.1), and
//! the judgement of one that is sent to be stored.

use std::collections::HashSet;
use std::fmt;
use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::{Number, Value};

/// The only `schemaVersion` there is.
const SCHEMA_VERSION: u64 = 1;
/// The longest template or item ID, in bytes.
pub const MAX_ID: usize = 128;

/// Whether `id` can be the ID of a template or of an item: 1 to [`MAX_ID`] ASCII letters, digits,
/// `.`, `_` and `-`, the first a letter or digit, so that it is one segment of a path as it is.
pub fn is_id(id: &str) -> bool {
    id.len() <= MAX_ID
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A value that is read from a JSON object only: the derived reader of a struct also takes an
/// array of its members in order.
#[derive(Debug)]
pub struct Object<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Members<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        deserializer.deserialize_map(Members(PhantomData))
    }
}

/// An optional member that, when it is there, holds a value: the schema allows no `null` in the
/// place of an absent member.
pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// A template.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Template {
    pub schema_version: u64,
    pub id: String,
    #[serde(default, deserialize_with = "present")]
    pub title_id: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    pub applies_to: Option<Object<AppliesTo>>,
    pub items: Vec<Object<Item>>,
}

/// The vehicles a template is for; a template without it is generic.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppliesTo {
    #[serde(default, deserialize_with = "present")]
    pub part_numbers: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    pub models: Option<Vec<String>>,
}

/// One field of a work record.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Item {
    pub id: String,
    #[serde(default, deserialize_with = "present")]
    pub label_id: Option<i64>,
    #[serde(rename = "type")]
    pub kind: ItemType,
    #[serde(default, deserialize_with = "present")]
    pub required: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub unit_id: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    pub choices: Option<Vec<Object<Choice>>>,
    #[serde(default, deserialize_with = "present")]
    pub criteria: Option<Object<Criteria>>,
    #[serde(default, deserialize_with = "present")]
    pub auto_fill: Option<Object<AutoFill>>,
}

/// A name of a closed list, read from a JSON string only: the derived reader of an enum also
/// takes an object of one member.
macro_rules! names {
    ($(#[$doc:meta])* $name:ident { $($variant:ident = $text:literal),+ }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
        #[serde(try_from = "String")]
        pub enum $name {
            $($variant),+
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(text: String) -> Result<Self, Self::Error> {
                match text.as_str() {
                    $($text => Ok(Self::$variant),)+
                    _ => Err(concat!("not a name of ", stringify!($name))),
                }
            }
        }
    };
}

names!(
    /// The type of an item's value.
    ItemType {
        Number = "number",
        Choice = "choice",
        Boolean = "boolean",
        Text = "text",
        Attachment = "attachment"
    }
);
names!(
    /// Where an auto-filled value comes from.
    Source {
        IrField = "irField",
        MonitorSet = "monitorSet",
        VehicleMeta = "vehicleMeta"
    }
);
names!(
    /// The piece of vehicle metadata an item is filled from.
    MetaKey {
        Vin = "vin",
        PartNumber = "partNumber",
        SwVersion = "swVersion",
        VciSerial = "vciSerial",
        CapturedAt = "capturedAt"
    }
);
names!(
    /// How one value is taken from a time series.
    Aggregate {
        Last = "last",
        Min = "min",
        Max = "max",
        Average = "average"
    }
);

/// One choice of a `choice` item.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Choice {
    pub value: String,
    #[serde(default, deserialize_with = "present")]
    pub label_id: Option<i64>,
}

/// What an item's value is validated and judged against.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Criteria {
    #[serde(default, deserialize_with = "present")]
    pub min: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    pub max: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    pub max_length: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    pub pass: Option<Object<Pass>>,
}

/// The condition of a pass.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Pass {
    #[serde(default, deserialize_with = "present")]
    pub min: Option<Number>,
    #[serde(default, deserialize_with = "present")]
    pub max: Option<Number>,
    #[serde(default, deserialize_with = "present")]
    pub equals: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    pub one_of: Option<Vec<Value>>,
}

/// How an item is filled from acquired values.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AutoFill {
    pub source: Source,
    #[serde(default, deserialize_with = "present")]
    pub field_id: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    pub meta_key: Option<MetaKey>,
    #[serde(default, deserialize_with = "present")]
    pub aggregate: Option<Aggregate>,
    #[serde(default, deserialize_with = "present")]
    pub allow_manual_override_as_separate_item: Option<String>,
}

/// Why a body is not a template the server stores. No text repeats a value of the body, except
/// where the parser's own does.
#[derive(Debug, thiserror::Error)]
pub enum Invalid {
    #[error("not the JSON of a template: {0}")]
    Shape(#[from] serde_json::Error),
    #[error("schemaVersion is not 1")]
    SchemaVersion,
    #[error("the template's ID is not an ID")]
    TemplateId,
    #[error("there is no item")]
    NoItems,
    #[error("the ID of item {0} is not an ID")]
    ItemId(usize),
    #[error("item {0} has the ID of an earlier item")]
    DuplicateItem(usize),
    #[error("item {0} is a choice without choices")]
    NoChoices(usize),
    #[error("item {0} has a choice value that is repeated or holds a control character")]
    ChoiceValue(usize),
    #[error("item {0} is an attachment with autoFill")]
    AttachmentAutoFill(usize),
    #[error("item {0} names no other item for a manual override")]
    ManualOverride(usize),
}

/// The template that `body` holds, when the schema and the rules below accept it: beyond the
/// schema, template and item IDs are [`is_id`]s, item IDs and an item's choice values are
/// unique, and a manual override names another item of the template.
pub fn judge(body: &[u8]) -> Result<Template, Invalid> {
    let Object(template) = serde_json::from_slice::<Object<Template>>(body)?;
    if template.schema_version != SCHEMA_VERSION {
        return Err(Invalid::SchemaVersion);
    }
    if !is_id(&template.id) {
        return Err(Invalid::TemplateId);
    }
    if template.items.is_empty() {
        return Err(Invalid::NoItems);
    }
    let mut ids = HashSet::new();
    for (at, Object(item)) in template.items.iter().enumerate() {
        if !is_id(&item.id) {
            return Err(Invalid::ItemId(at));
        }
        if !ids.insert(item.id.as_str()) {
            return Err(Invalid::DuplicateItem(at));
        }
    }
    for (at, Object(item)) in template.items.iter().enumerate() {
        let choices = item.choices.as_deref();
        if item.kind == ItemType::Choice && choices.is_none_or(<[_]>::is_empty) {
            return Err(Invalid::NoChoices(at));
        }
        let mut values = HashSet::new();
        for Object(choice) in choices.unwrap_or_default() {
            if choice.value.chars().any(char::is_control) || !values.insert(&choice.value) {
                return Err(Invalid::ChoiceValue(at));
            }
        }
        let Some(Object(fill)) = &item.auto_fill else {
            continue;
        };
        if item.kind == ItemType::Attachment {
            return Err(Invalid::AttachmentAutoFill(at));
        }
        if let Some(other) = &fill.allow_manual_override_as_separate_item
            && (*other == item.id || !ids.contains(other.as_str()))
        {
            return Err(Invalid::ManualOverride(at));
        }
    }
    Ok(template)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn judged(template: &Value) -> Result<Template, Invalid> {
        judge(template.to_string().as_bytes())
    }

    /// A template of the given items.
    fn of(items: &Value) -> Value {
        json!({ "schemaVersion": 1, "id": "com.example.t", "items": items })
    }

    #[test]
    fn the_schemas_example_is_accepted() {
        let example = include_bytes!("../../../../schemas/record-template.example.json");
        let template = judge(example).expect("the example");
        assert_eq!(template.id, "com.example.record.reprogram-check");
        assert!(!template.items.is_empty());
    }

    #[test]
    fn what_the_schema_refuses_is_refused() {
        let item = json!({ "id": "a", "type": "text" });
        let good = of(&json!([item]));
        judged(&good).expect("the plain template");
        let with = |member: &str, value: Value| {
            let mut template = good.clone();
            template[member] = value;
            template
        };
        for (what, template) in [
            ("an unknown member", with("extra", json!(1))),
            ("another schema version", with("schemaVersion", json!(2))),
            ("a version that is text", with("schemaVersion", json!("1"))),
            ("a null title", with("titleId", Value::Null)),
            ("an array for an object", with("appliesTo", json!([[], []]))),
            ("no items member", json!({ "schemaVersion": 1, "id": "t" })),
            ("no items", of(&json!([]))),
            ("an item as an array", of(&json!([["a", 1, "text"]]))),
            (
                "an unknown type",
                of(&json!([{ "id": "a", "type": "date" }])),
            ),
            (
                "a type as an object",
                of(&json!([{ "id": "a", "type": { "text": null } }])),
            ),
            ("no type", of(&json!([{ "id": "a" }]))),
            (
                "an unknown item member",
                of(&json!([{ "id": "a", "type": "text", "hint": "x" }])),
            ),
            (
                "an unknown criterion",
                of(&json!([{ "id": "a", "type": "text", "criteria": { "pattern": "x" } }])),
            ),
            (
                "a choice without choices",
                of(&json!([{ "id": "a", "type": "choice" }])),
            ),
            (
                "a choice with an empty list",
                of(&json!([{ "id": "a", "type": "choice", "choices": [] }])),
            ),
            (
                "an attachment with autoFill",
                of(&json!([{ "id": "a", "type": "attachment",
                    "autoFill": { "source": "irField" } }])),
            ),
            (
                "autoFill without a source",
                of(&json!([{ "id": "a", "type": "text", "autoFill": {} }])),
            ),
        ] {
            judged(&template).expect_err(what);
        }
        judge(b"not JSON").expect_err("not JSON");
        judge(b"[1, \"t\", null, null, []]").expect_err("an array for a template");
    }

    #[test]
    fn numbers_names_and_nesting_the_reader_does_not_take_are_refused() {
        let body = |version: &str, item: &str| {
            format!(r#"{{"schemaVersion":{version},"id":"t","items":[{{"id":"a",{item}}}]}}"#)
        };
        let text = r#""type":"text""#;
        judge(body("1", text).as_bytes()).expect("the plain template");
        for (what, body) in [
            ("a fraction for the version", body("1.0", text)),
            (
                "an exponent for an integer",
                body("1", r#""type":"text","labelId":1e3"#),
            ),
            (
                "an integer past i64",
                body("1", r#""type":"text","labelId":9223372036854775808"#),
            ),
            (
                "a number past f64",
                body("1", r#""type":"number","criteria":{"min":1e400}"#),
            ),
            (
                "a repeated member",
                body("1", r#""type":"text","type":"text""#),
            ),
        ] {
            judge(body.as_bytes()).expect_err(what);
        }
        // The template, its items, the item, its criteria and the pass are five levels.
        let nested = |depth: usize| {
            let (open, close) = ("[".repeat(depth - 5), "]".repeat(depth - 5));
            body(
                "1",
                &format!(r#""type":"text","criteria":{{"pass":{{"equals":{open}{close}}}}}"#),
            )
        };
        judge(nested(127).as_bytes()).expect("127 levels");
        judge(nested(128).as_bytes()).expect_err("128 levels");
    }

    #[test]
    fn ids_and_references_must_hold_together() {
        let text = |id: &str| json!({ "id": id, "type": "text" });
        assert!(matches!(
            judged(&of(&json!([text("a"), text("a")]))),
            Err(Invalid::DuplicateItem(1))
        ));
        let repeated = of(&json!([{ "id": "a", "type": "choice",
            "choices": [{ "value": "ok" }, { "value": "ok" }] }]));
        assert!(matches!(judged(&repeated), Err(Invalid::ChoiceValue(0))));
        let control = of(&json!([{ "id": "a", "type": "choice",
            "choices": [{ "value": "a\u{7}" }] }]));
        assert!(matches!(judged(&control), Err(Invalid::ChoiceValue(0))));
        let override_of = |other: &str| {
            of(&json!([
                { "id": "a", "type": "number", "autoFill": {
                    "source": "monitorSet", "allowManualOverrideAsSeparateItem": other } },
                text("b"),
            ]))
        };
        judged(&override_of("b")).expect("another item");
        for other in ["a", "c"] {
            assert!(
                matches!(judged(&override_of(other)), Err(Invalid::ManualOverride(0))),
                "{other}"
            );
        }
    }

    #[test]
    fn an_id_is_one_plain_path_segment() {
        for good in ["a", "7", "com.example.record-1_x", &"a".repeat(MAX_ID)] {
            assert!(is_id(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            "-a",
            "a/b",
            "a b",
            "a%2F",
            "ä",
            &"a".repeat(MAX_ID + 1),
        ] {
            assert!(!is_id(bad), "{bad}");
        }
    }
}
