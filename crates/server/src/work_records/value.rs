//! Whether an item of a record template takes a value (design 4.3.1, ADR-585), for every writer
//! of work-record values. Who may write an item is each writer's own question; this judges the
//! value against the item's type and criteria.

use serde_json::Value;

use crate::record_templates::template::{Criteria, Item, ItemType, Object};

/// Why a value is not one of the item's. No text repeats the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refused {
    #[error("an attachment item holds no value")]
    Attachment,
    #[error("the value is not of the item's type")]
    Type,
    #[error("the number is outside the item's bounds")]
    Bounds,
    #[error("the value is not one of the item's choices")]
    Choice,
    #[error("the text is longer than the item takes")]
    Length,
    #[error("the text holds a control character")]
    ControlCharacter,
}

/// Whether `text` holds a control character other than line feed, carriage return and tab. Such
/// a text is not stored: the database takes no U+0000.
pub(crate) fn has_refused_control(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

/// Judges `value` for `item`. `null`, which clears an item, passes every type but `attachment`.
/// `criteria.min`, `criteria.max` and `criteria.maxLength` bound a value (inclusive, a length in
/// Unicode scalar values); `criteria.pass` refuses nothing: it gives the value's verdict
/// ([`super::judgement`]).
pub(crate) fn judge(item: &Item, value: &Value) -> Result<(), Refused> {
    if value.is_null() && item.kind != ItemType::Attachment {
        return Ok(());
    }
    let criteria: Option<&Criteria> = item.criteria.as_ref().map(|Object(criteria)| criteria);
    match item.kind {
        ItemType::Number => {
            let number = value.as_f64().ok_or(Refused::Type)?;
            let below = criteria.and_then(|c| c.min).is_some_and(|min| number < min);
            let above = criteria.and_then(|c| c.max).is_some_and(|max| number > max);
            if below || above {
                return Err(Refused::Bounds);
            }
        }
        ItemType::Boolean => {
            value.as_bool().ok_or(Refused::Type)?;
        }
        ItemType::Choice => {
            let chosen = value.as_str().ok_or(Refused::Type)?;
            let choices = item.choices.as_deref().unwrap_or_default();
            if !choices.iter().any(|Object(choice)| choice.value == chosen) {
                return Err(Refused::Choice);
            }
        }
        ItemType::Text => {
            let text = value.as_str().ok_or(Refused::Type)?;
            let longest = criteria.and_then(|c| c.max_length);
            // A negative bound takes no text at all.
            if longest.is_some_and(|max| {
                usize::try_from(max).map_or(true, |max| text.chars().count() > max)
            }) {
                return Err(Refused::Length);
            }
            if has_refused_control(text) {
                return Err(Refused::ControlCharacter);
            }
        }
        ItemType::Attachment => return Err(Refused::Attachment),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(definition: Value) -> Item {
        let Object(item) = serde_json::from_value::<Object<Item>>(definition).unwrap();
        item
    }

    #[test]
    fn each_type_takes_its_values_and_refuses_the_rest() {
        let number = item(json!({ "id": "a", "type": "number",
            "criteria": { "min": -1.5, "max": 20, "pass": { "min": 12.5 } } }));
        let choice = item(json!({ "id": "a", "type": "choice",
            "choices": [{ "value": "ok" }, { "value": "ng" }] }));
        let boolean = item(json!({ "id": "a", "type": "boolean" }));
        let text = item(json!({ "id": "a", "type": "text", "criteria": { "maxLength": 3 } }));
        let unbounded = item(json!({ "id": "a", "type": "text" }));
        for (item, value) in [
            (&number, json!(-1.5)),
            (&number, json!(20)),
            // Fails `pass`, which refuses nothing.
            (&number, json!(3)),
            (&choice, json!("ng")),
            (&boolean, json!(true)),
            (&boolean, json!(false)),
            (&text, json!("")),
            (&text, json!("ééé")),
            (&text, json!("a\n\t")),
            (&unbounded, json!("\r\n a long text")),
        ] {
            assert_eq!(judge(item, &value), Ok(()), "{value}");
        }
        for item in [&number, &choice, &boolean, &text] {
            assert_eq!(judge(item, &Value::Null), Ok(()));
        }
        for (item, value, why) in [
            (&number, json!(-1.6), Refused::Bounds),
            (&number, json!(20.001), Refused::Bounds),
            (&number, json!("12.5"), Refused::Type),
            (&number, json!(true), Refused::Type),
            (&number, json!([1]), Refused::Type),
            (&number, json!({ "v": 1 }), Refused::Type),
            (&choice, json!("OK"), Refused::Choice),
            (&choice, json!(""), Refused::Choice),
            (&choice, json!(1), Refused::Type),
            (&boolean, json!("true"), Refused::Type),
            (&boolean, json!(0), Refused::Type),
            (&boolean, json!(1), Refused::Type),
            (&text, json!("abcd"), Refused::Length),
            (&text, json!(1), Refused::Type),
            (&unbounded, json!("a\u{0}"), Refused::ControlCharacter),
            (&unbounded, json!("\u{7}"), Refused::ControlCharacter),
            (&unbounded, json!("\u{7f}"), Refused::ControlCharacter),
            (&unbounded, json!("\u{85}"), Refused::ControlCharacter),
        ] {
            assert_eq!(judge(item, &value), Err(why), "{value}");
        }
        let attachment = item(json!({ "id": "a", "type": "attachment" }));
        for value in [Value::Null, json!("a")] {
            assert_eq!(judge(&attachment, &value), Err(Refused::Attachment));
        }
    }

    #[test]
    fn a_bound_of_another_type_is_ignored_and_an_impossible_one_takes_only_null() {
        let text = item(json!({ "id": "a", "type": "text", "criteria": { "min": 5, "max": 1 } }));
        assert_eq!(judge(&text, &json!("0")), Ok(()));
        let number = item(json!({ "id": "a", "type": "number", "criteria": { "maxLength": 0 } }));
        assert_eq!(judge(&number, &json!(12345)), Ok(()));
        for definition in [
            json!({ "id": "a", "type": "number", "criteria": { "min": 2, "max": 1 } }),
            json!({ "id": "a", "type": "text", "criteria": { "maxLength": -1 } }),
        ] {
            let item = item(definition);
            for value in [json!(1), json!(2), json!("")] {
                judge(&item, &value).expect_err("no value fits");
            }
            assert_eq!(judge(&item, &Value::Null), Ok(()));
        }
    }
}
