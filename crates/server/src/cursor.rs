//! The text of a position in a paged list or a feed: a client passes it back without reading it.
//! It is the unpadded base64url of a JSON array. It is not signed; a reader judges the values it
//! holds. [`query_pairs`] reads the query that carries it.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Why a text is not a cursor of the expected shape.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CursorError {
    #[error("the cursor is not base64url: {0}")]
    Encoding(#[from] base64::DecodeError),
    #[error("the cursor does not hold the expected values: {0}")]
    Shape(#[from] serde_json::Error),
}

/// The `name=value` pairs of a request's query, in order, and `None` for a part without `=`.
/// An absent or empty query has none. Nothing is percent-decoded.
pub(crate) fn query_pairs(query: Option<&str>) -> impl Iterator<Item = Option<(&str, &str)>> {
    query
        .filter(|q| !q.is_empty())
        .into_iter()
        .flat_map(|q| q.split('&'))
        .map(|part| part.split_once('='))
}

/// The cursor that holds `values`, a JSON array.
pub(crate) fn encode(values: &Value) -> String {
    URL_SAFE_NO_PAD.encode(values.to_string())
}

/// The values the cursor holds.
pub(crate) fn decode<T: DeserializeOwned>(cursor: &str) -> Result<T, CursorError> {
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor)?)?)
}
