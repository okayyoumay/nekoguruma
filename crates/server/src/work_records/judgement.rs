//! The verdict of a work-record value against its item's `criteria.pass`, and whether a value is
//! empty for the item's `required` flag (design 4.3.1, ADR-602). The write and the reads of work
//! records judge here; the browser shows the same rule while a value is typed
//! (`web/src/judgement.ts`), and `tests/data/record-judgement-cases.json` holds both to it.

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

/// `min` and `max` are inclusive bounds of a number.
fn meets(pass: &Pass, value: &Value) -> bool {
    let number = value.as_f64();
    pass.min
        .is_none_or(|min| number.is_some_and(|number| number >= min))
        && pass
            .max
            .is_none_or(|max| number.is_some_and(|number| number <= max))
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
        (Value::Number(a), Value::Number(b)) => numbers_equal(a, b),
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

/// Two integers are compared exactly, any other pair as 64-bit floats.
fn numbers_equal(a: &Number, b: &Number) -> bool {
    let integer = |n: &Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    match (integer(a), integer(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a.as_f64() == b.as_f64(),
    }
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

    /// Integers that a 64-bit float cannot tell apart are two values; JavaScript has no such
    /// pair, so the shared cases cannot hold it.
    #[test]
    fn integers_past_a_floats_precision_are_compared_exactly() {
        let a = Value::from(9_007_199_254_740_993_u64);
        let b = Value::from(9_007_199_254_740_992_u64);
        assert!(!json_equal(&a, &b));
        assert!(json_equal(&a, &a));
    }
}
