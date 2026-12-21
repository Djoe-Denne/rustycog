use axum::{
    extract::{MatchedPath, Request},
    http::{HeaderMap, HeaderValue},
    middleware::Next,
    response::Response,
};
use std::time::Instant;
use tracing::{info_span, Instrument};
use uuid::Uuid;

use super::middleware_auth::AuthUser;

#[cfg(test)]
#[path = "route_trace_tests.rs"]
mod route_trace_tests;

/// Header name for request ID
pub const X_REQUEST_ID: &str = "x-request-id";
/// Header name for correlation ID
pub const X_CORRELATION_ID: &str = "x-correlation-id";

// Dynamic path segments can carry invitation proofs or other private values.
// The router's registered template is safe to record even on rejected requests.
pub(super) fn trace_path<B>(request: &Request<B>) -> &str {
    request
        .extensions()
        .get::<MatchedPath>()
        .map_or("<unmatched>", MatchedPath::as_str)
}

/// Track each request by its method and registered route template.
///
/// The `path` field is `<unmatched>` when the router supplied no template.
/// Request path values and queries are never included in this field.
pub async fn tracing_middleware(mut request: Request, next: Next) -> Response {
    let start_time = Instant::now();

    // Clone the header first so the immutable borrow ends before headers_mut().
    let existing_correlation_id = request
        .headers()
        .get(X_CORRELATION_ID)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);

    let correlation_id = existing_correlation_id.unwrap_or_else(|| {
        let id = Uuid::new_v4().to_string();
        // UUID string is ASCII and valid as an HTTP header value
        if let Ok(header_value) = HeaderValue::try_from(id.as_str()) {
            request.headers_mut().insert(X_CORRELATION_ID, header_value);
        }
        id
    });

    // Extract request ID if present
    let request_id = request
        .headers()
        .get(X_REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .map(std::string::ToString::to_string);

    // Extract user ID from request extensions if authenticated
    let user_id = request
        .extensions()
        .get::<AuthUser>()
        .map(|auth_user| auth_user.user_id);

    let method = request.method().clone();
    let path = trace_path(&request);

    // Create a span with all available information
    let span = request_id.as_ref().map_or_else(
        || {
            user_id.as_ref().map_or_else(
                || {
                    info_span!(
                        "http_request",
                        %method,
                        %path,
                        %correlation_id,
                        response_time_ms = tracing::field::Empty,
                        status_code = tracing::field::Empty,
                    )
                },
                |uid| {
                    info_span!(
                        "http_request",
                        %method,
                        %path,
                        %correlation_id,
                        user_id = %uid,
                        response_time_ms = tracing::field::Empty,
                        status_code = tracing::field::Empty,
                    )
                },
            )
        },
        |req_id| {
            user_id.as_ref().map_or_else(
                || {
                    info_span!(
                        "http_request",
                        %method,
                        %path,
                        %correlation_id,
                        request_id = %req_id,
                        response_time_ms = tracing::field::Empty,
                        status_code = tracing::field::Empty,
                    )
                },
                |uid| {
                    info_span!(
                        "http_request",
                        %method,
                        %path,
                        %correlation_id,
                        request_id = %req_id,
                        user_id = %uid,
                        response_time_ms = tracing::field::Empty,
                        status_code = tracing::field::Empty,
                    )
                },
            )
        },
    );

    // Process the request within the span
    let response = next.run(request).instrument(span.clone()).await;

    // Calculate response time and record final span data
    let duration = start_time.elapsed();
    let status_code = response.status().as_u16();

    span.record("response_time_ms", duration.as_millis());
    span.record("status_code", status_code);

    response
}

/// Extract correlation ID from request headers
#[must_use]
pub fn get_correlation_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get(X_CORRELATION_ID)
        .and_then(|v| v.to_str().ok())
        .map(std::string::ToString::to_string)
}

/// Extract request ID from request headers
#[must_use]
pub fn get_request_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get(X_REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .map(std::string::ToString::to_string)
}
