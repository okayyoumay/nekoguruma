//! What a read of a work record adds to the stored document: each item's verdict where none is
//! stored, and whether the record is complete (design 4.3.1, ADR-602). The stored values pass
//! through as the text the database answered.

use std::collections::{BTreeMap, HashMap};

use axum::http::StatusCode;
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};

use super::judgement::{self, Verdict};
use crate::problem::Problem;
use crate::record_templates::template::{self, Item, Object, Template};

/// The members of a document, each as the text it has.
type Members = BTreeMap<String, Box<RawValue>>;

/// A template version that does not read back as a template.
#[derive(Debug, thiserror::Error)]
#[error("a stored record template does not read back")]
pub(crate) struct DamagedTemplate {
    id: String,
    version: i32,
    #[source]
    error: template::Invalid,
}

impl DamagedTemplate {
    /// Logs the template and answers the 500.
    pub(crate) fn answer(&self) -> Problem {
        tracing::error!(
            template_id = %self.id,
            template_version = self.version,
            error = %self.error,
            "work records failed: a stored record template does not read back"
        );
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, super::FAILED)
    }
}

/// The template that a stored body holds.
pub(crate) fn stored_template(
    id: String,
    version: i32,
    body: &str,
) -> Result<Template, DamagedTemplate> {
    template::judge(body.as_bytes()).map_err(|error| DamagedTemplate { id, version, error })
}

/// A judged record: its document's members, and the IDs, in the template's order, of the required
/// items without a value and of the items whose verdict is `ng`.
pub(crate) struct Judged<'a> {
    members: Members,
    missing_required: Vec<&'a str>,
    failed: Vec<&'a str>,
}

impl Judged<'_> {
    /// The `WorkRecord`: the stored members and items, `complete`, `missingRequired` and
    /// `failed`.
    pub(crate) fn record(mut self) -> serde_json::Result<String> {
        self.put("complete", &self.missing_required.is_empty())?;
        let missing = to_raw_value(&self.missing_required)?;
        self.members.insert("missingRequired".to_owned(), missing);
        let failed = to_raw_value(&self.failed)?;
        self.members.insert("failed".to_owned(), failed);
        serde_json::to_string(&self.members)
    }

    /// The record's entry of a list: the stored members without the items, `complete` and
    /// `failedCount`.
    pub(crate) fn summary(mut self) -> serde_json::Result<Box<RawValue>> {
        self.members.remove("items");
        self.put("complete", &self.missing_required.is_empty())?;
        self.put("failedCount", &self.failed.len())?;
        to_raw_value(&self.members)
    }

    fn put(&mut self, name: &str, value: &impl serde::Serialize) -> serde_json::Result<()> {
        self.members.insert(name.to_owned(), to_raw_value(value)?);
        Ok(())
    }
}

/// The members of a `WorkRecordItem` with its verdict: the stored one, or the one judged now where
/// none is stored. Answers the item's value and verdict too.
fn judge_item(
    members: &mut Members,
    item: Option<&Item>,
) -> serde_json::Result<(Value, Option<String>)> {
    let value = match members.get("value") {
        Some(value) => serde_json::from_str(value.get())?,
        None => Value::Null,
    };
    let mut verdict: Option<String> = match members.get("verdict") {
        Some(verdict) => serde_json::from_str(verdict.get())?,
        None => None,
    };
    if verdict.is_none() {
        verdict = item
            .and_then(|item| judgement::verdict(item, &value))
            .map(|verdict| verdict.name().to_owned());
        members.insert("verdict".to_owned(), to_raw_value(&verdict)?);
    }
    Ok((value, verdict))
}

/// Judges the document of a record with its items against the record's template version.
pub(crate) fn judge<'a>(document: &str, template: &'a Template) -> serde_json::Result<Judged<'a>> {
    let mut members: Members = serde_json::from_str(document)?;
    let mut items: Vec<Members> = match members.get("items") {
        Some(items) => serde_json::from_str(items.get())?,
        None => Vec::new(),
    };
    // Whether each item with a row is empty, and whether it failed.
    let mut judged = HashMap::new();
    for item in &mut items {
        let id: String = match item.get("itemId") {
            Some(id) => serde_json::from_str(id.get())?,
            None => continue,
        };
        let definition = template
            .items
            .iter()
            .find(|Object(definition)| definition.id == id);
        let (value, verdict) = judge_item(item, definition.map(|Object(definition)| definition))?;
        let failed = verdict.as_deref() == Some(Verdict::Ng.name());
        judged.insert(id, (judgement::is_empty(&value), failed));
    }
    members.insert("items".to_owned(), to_raw_value(&items)?);
    let mut missing_required = Vec::new();
    let mut failed = Vec::new();
    for Object(definition) in &template.items {
        let (empty, ng) = judged.get(&definition.id).copied().unwrap_or((true, false));
        if definition.required == Some(true) && empty {
            missing_required.push(definition.id.as_str());
        }
        if ng {
            failed.push(definition.id.as_str());
        }
    }
    Ok(Judged {
        members,
        missing_required,
        failed,
    })
}

/// The `WorkRecordItem` of `document` with its verdict.
pub(crate) fn item(document: &str, definition: &Item) -> serde_json::Result<String> {
    let mut members: Members = serde_json::from_str(document)?;
    judge_item(&mut members, Some(definition))?;
    serde_json::to_string(&members)
}
