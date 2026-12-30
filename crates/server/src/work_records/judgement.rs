//! The verdict of a work-record value against its item's `criteria.pass`, and whether a value is
//! empty for the item's `required` flag (design 4.3.1, ADR-602). The write and the reads of work
//! records judge here; the browser shows the same rule while a value is typed
//! (`web/src/judgement.ts`), and `tests/data/record-judgement-cases.json` holds both to it.

use std::cmp::Ordering;

use serde_json::{Number, Value};

use crate::record_templates::template::{Item, Object, Pass};

/// Whether a value meets its item's pass condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Ok,
    Ng,
}

impl Verdict {
    /// The verdict's name in the database and in documents.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Ng => "ng",
        }
    }
}

/// Whether `value` is no value: `null`, or a string of nothing but white space. `false` and 0 are
/// values.
pub(crate) fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// The verdict of `value` for `item`; `None` for an item without `criteria.pass` and for an empty
/// value. `Ok` when the value meets every condition the pass states. A condition that the value
/// cannot meet, such as `min` for a text, is not met.
pub(crate) fn verdict(item: &Item, value: &Value) -> Option<Verdict> {
    let Object(pass) = item.criteria.as_ref()?.0.pass.as_ref()?;
    if is_empty(value) {
        return None;
    }
    Some(if meets(pass, value) {
        Verdict::Ok
    } else {
        Verdict::Ng
    })
}

/// `min` and `max` are inclusive bounds of a number, compared by [`compare`].
fn meets(pass: &Pass, value: &Value) -> bool {
    let number = value.as_number();
    pass.min
        .as_ref()
        .is_none_or(|min| number.is_some_and(|number| compare(number, min).is_ge()))
        && pass
            .max
            .as_ref()
            .is_none_or(|max| number.is_some_and(|number| compare(number, max).is_le()))
        && pass
            .equals
            .as_ref()
            .is_none_or(|expected| json_equal(expected, value))
        && pass
            .one_of
            .as_ref()
            .is_none_or(|members| members.iter().any(|member| json_equal(member, value)))
}

/// Equality of JSON values, in which numbers are equal by value: `12` is `12.0`.
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => compare(a, b).is_eq(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| json_equal(a, b)))
        }
        _ => a == b,
    }
}

/// The order of two numbers by their exact values as parsed: a 64-bit integer is itself, any
/// other number the 64-bit float nearest to its text. Neither side is rounded to the other's kind,
/// so equality is transitive over integers and floats.
fn compare(a: &Number, b: &Number) -> Ordering {
    let integer = |n: &Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    let float = |n: &Number| {
        n.as_f64()
            .unwrap_or_else(|| panic!("a JSON number is a 64-bit integer or a float, not {n}"))
    };
    match (integer(a), integer(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(a), None) => integer_to_float(a, float(b)),
        (None, Some(b)) => integer_to_float(b, float(a)).reverse(),
        (None, None) => float(a)
            .partial_cmp(&float(b))
            .unwrap_or_else(|| panic!("JSON numbers are finite, so {a} and {b} have an order")),
    }
}

/// The order of a 64-bit integer and a finite float.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a floored float casts exactly or saturates past every 64-bit integer"
)]
fn integer_to_float(integer: i128, float: f64) -> Ordering {
    let floor = float.floor();
    // The cast is exact within the range of `i128` and saturates outside it, where the float is
    // beyond every 64-bit integer on the same side.
    integer.cmp(&(floor as i128)).then(if float > floor {
        Ordering::Less
    } else {
        Ordering::Equal
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Case {
        name: String,
        item: Value,
        value: Value,
        verdict: Option<String>,
        empty: bool,
    }

    #[test]
    fn the_shared_cases_are_judged_as_they_say() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../tests/data/record-judgement-cases.json"))
                .unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let Object(item) = serde_json::from_value::<Object<Item>>(case.item).unwrap();
            assert_eq!(is_empty(&case.value), case.empty, "{}", case.name);
            assert_eq!(
                verdict(&item, &case.value).map(Verdict::name),
                case.verdict.as_deref(),
                "{}",
                case.name
            );
        }
    }

    /// Numbers that a 64-bit float cannot tell apart are two values; JavaScript has no such
    /// pair, so the shared cases cannot hold them.
    #[test]
    fn numbers_past_a_floats_precision_are_compared_exactly() {
        const BELOW: &str = "9007199254740992";
        const ABOVE: &str = "9007199254740993";
        for (pass, value, expected) in [
            (format!(r#"{{"max":{BELOW}}}"#), ABOVE, Verdict::Ng),
            (format!(r#"{{"max":{BELOW}.0}}"#), ABOVE, Verdict::Ng),
            (format!(r#"{{"max":{ABOVE}}}"#), ABOVE, Verdict::Ok),
            (format!(r#"{{"min":{ABOVE}}}"#), BELOW, Verdict::Ng),
            (
                format!(r#"{{"min":{ABOVE}}}"#),
                "9007199254740992.0",
                Verdict::Ng,
            ),
            (format!(r#"{{"equals":{BELOW}}}"#), ABOVE, Verdict::Ng),
            (format!(r#"{{"equals":{BELOW}.0}}"#), ABOVE, Verdict::Ng),
            (format!(r#"{{"equals":{BELOW}.0}}"#), BELOW, Verdict::Ok),
            (
                format!(r#"{{"oneOf":[[{ABOVE}]]}}"#),
                "[9007199254740992]",
                Verdict::Ng,
            ),
            (
                r#"{"max":1e300}"#.to_owned(),
                "18446744073709551615",
                Verdict::Ok,
            ),
            (
                r#"{"min":-1e300}"#.to_owned(),
                "-9223372036854775808",
                Verdict::Ok,
            ),
        ] {
            let item = format!(r#"{{"id":"a","type":"number","criteria":{{"pass":{pass}}}}}"#);
            let Object(item) = serde_json::from_str::<Object<Item>>(&item).unwrap();
            let value: Value = serde_json::from_str(value).unwrap();
            assert_eq!(verdict(&item, &value), Some(expected), "{pass} {value}");
        }
    }
}
