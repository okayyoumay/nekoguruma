//! The local profile's request guard (design 13.3, ADR-456): the decision of
//! `ngr_local_guard::decide` with the listener's port, its pinned origin and an absent Origin
//! allowed (the agent, curl and same-origin browser GETs send none), answered as a problem
//! document. It is one middleware that wraps the whole route table as a service (`router()`), so
//! it runs before routing for every request and a rejected request never gets a method router's
//! answer.

use axum::extract::{Request, State};
use axum::http::header;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ngr_local_guard::{BAD_TARGET, Decision, Rules, decide, pinned_origin};

use crate::problem::Problem;

/// The middleware: applies [`decide`] with the listener's port and its pinned origin.
pub async fn guard(State(port): State<u16>, request: Request, next: Next) -> Response {
    let origin = pinned_origin(port);
    let rules = Rules {
        port,
        origin: &origin,
        require_origin: false,
    };
    match decide(&rules, request.uri(), request.headers()) {
        Decision::Pass => next.run(request).await,
        Decision::Reject(status, title) => Problem::new(status, title).into_response(),
        Decision::Redirect(location) => {
            // The location holds only the pinned origin and a request target that the HTTP
            // parser accepted, so it is a valid header value; refuse rather than panic if not.
            match HeaderValue::from_str(&location) {
                Ok(value) => {
                    let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
                    let headers = response.headers_mut();
                    headers.insert(header::LOCATION, value);
                    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    response
                }
                Err(_) => Problem::new(StatusCode::BAD_REQUEST, BAD_TARGET).into_response(),
            }
        }
    }
}
